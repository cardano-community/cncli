use pallas_network::miniprotocols::chainsync::{
    ClientError, HeaderContent, IntersectResponse, Message, NextResponse, State, Tip, MESSAGE_SIZE_LIMIT,
};
use pallas_network::miniprotocols::Point;
use pallas_network::multiplexer::{AgentChannel, ChannelBuffer};
use tracing::debug;

pub(super) const DEFAULT_PIPELINE_WINDOW: usize = 64;
const MAX_PIPELINE_WINDOW: usize = 256;

/// Pipelined node-to-node ChainSync client over `pallas_network::multiplexer::ChannelBuffer`.
///
/// Allows multiple `RequestNext` messages to remain in flight while catching up,
/// while enforcing the N2N `MESSAGE_SIZE_LIMIT` on every inbound message.
pub(super) struct PipelinedChainSyncClient {
    state: State,
    buffer: ChannelBuffer,
    in_flight: usize,
}

impl PipelinedChainSyncClient {
    pub(super) fn new(channel: AgentChannel) -> Self {
        Self {
            state: State::Idle,
            buffer: ChannelBuffer::new(channel),
            in_flight: 0,
        }
    }

    pub(super) fn state(&self) -> &State {
        &self.state
    }

    pub(super) fn has_agency(&self) -> bool {
        self.state == State::Idle
    }

    pub(super) fn in_flight(&self) -> usize {
        self.in_flight
    }

    pub(super) fn can_pipeline_request_next(&self) -> bool {
        matches!(self.state, State::Idle | State::CanAwait)
    }

    fn complete_one_in_flight(&mut self) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.state = if self.in_flight > 0 {
            State::CanAwait
        } else {
            State::Idle
        };
    }

    async fn send_message(&mut self, msg: &Message<HeaderContent>) -> Result<(), ClientError> {
        if !self.has_agency() {
            return Err(ClientError::AgencyIsTheirs);
        }
        match (&self.state, msg) {
            (State::Idle, Message::RequestNext | Message::FindIntersect(_) | Message::Done) => {}
            _ => return Err(ClientError::InvalidOutbound),
        }
        self.buffer.send_msg_chunks(msg).await.map_err(ClientError::Plexer)
    }

    async fn recv_message(&mut self) -> Result<Message<HeaderContent>, ClientError> {
        if self.has_agency() {
            return Err(ClientError::AgencyIsOurs);
        }
        let msg: Message<HeaderContent> = self
            .buffer
            .recv_full_msg_with_limit(MESSAGE_SIZE_LIMIT)
            .await
            .map_err(ClientError::Plexer)?;
        match (&self.state, &msg) {
            (State::CanAwait, Message::RollForward(_, _) | Message::RollBackward(_, _) | Message::AwaitReply)
            | (State::MustReply, Message::RollForward(_, _) | Message::RollBackward(_, _))
            | (State::Intersect, Message::IntersectFound(_, _) | Message::IntersectNotFound(_)) => Ok(msg),
            _ => Err(ClientError::InvalidInbound),
        }
    }

    pub(super) async fn find_intersect(&mut self, points: Vec<Point>) -> Result<IntersectResponse, ClientError> {
        let msg = Message::FindIntersect(points);
        self.send_message(&msg).await?;
        self.state = State::Intersect;
        debug!("send find intersect");

        match self.recv_message().await? {
            Message::IntersectFound(point, tip) => {
                self.state = State::Idle;
                Ok((Some(point), tip))
            }
            Message::IntersectNotFound(tip) => {
                self.state = State::Idle;
                Ok((None, tip))
            }
            _ => Err(ClientError::InvalidInbound),
        }
    }

    pub(super) async fn intersect_tip(&mut self) -> Result<Point, ClientError> {
        let (_, Tip(point, _)) = self.find_intersect(vec![Point::Origin]).await?;
        debug!(?point, "found tip value");
        let (point, _) = self.find_intersect(vec![point]).await?;
        point.ok_or(ClientError::IntersectionNotFound)
    }

    pub(super) async fn send_request_next_n(&mut self, count: usize) -> Result<(), ClientError> {
        if count == 0 {
            return Ok(());
        }
        if !self.can_pipeline_request_next() {
            return Err(ClientError::AgencyIsTheirs);
        }
        let new_in_flight = self.in_flight.checked_add(count).ok_or(ClientError::InvalidOutbound)?;

        let msg = Message::<HeaderContent>::RequestNext;
        for _ in 0..count {
            self.buffer.send_msg_chunks(&msg).await.map_err(ClientError::Plexer)?;
        }
        self.in_flight = new_in_flight;
        self.state = State::CanAwait;
        Ok(())
    }

    pub(super) async fn recv_next(&mut self) -> Result<NextResponse<HeaderContent>, ClientError> {
        match self.state {
            State::CanAwait => match self.recv_message().await? {
                Message::AwaitReply => {
                    self.state = State::MustReply;
                    Ok(NextResponse::Await)
                }
                Message::RollForward(header, tip) => {
                    self.complete_one_in_flight();
                    Ok(NextResponse::RollForward(header, tip))
                }
                Message::RollBackward(point, tip) => {
                    self.complete_one_in_flight();
                    Ok(NextResponse::RollBackward(point, tip))
                }
                _ => Err(ClientError::InvalidInbound),
            },
            State::MustReply => match self.recv_message().await? {
                Message::RollForward(header, tip) => {
                    self.complete_one_in_flight();
                    Ok(NextResponse::RollForward(header, tip))
                }
                Message::RollBackward(point, tip) => {
                    self.complete_one_in_flight();
                    Ok(NextResponse::RollBackward(point, tip))
                }
                _ => Err(ClientError::InvalidInbound),
            },
            _ => Err(ClientError::AgencyIsOurs),
        }
    }

    pub(super) async fn send_done(&mut self) -> Result<(), ClientError> {
        let msg = Message::Done;
        self.send_message(&msg).await?;
        self.state = State::Done;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PipelineMode {
    StopAtTip,
    FollowTip,
}

pub(super) struct Pipeline {
    mode: PipelineMode,
    max_in_flight: usize,
    min_refill: usize,
    peer_tip: Option<u64>,
    local_height: Option<u64>,
}

impl Pipeline {
    fn new(mode: PipelineMode, max_in_flight: usize) -> Self {
        let max_in_flight = max_in_flight.clamp(1, MAX_PIPELINE_WINDOW);
        Self {
            mode,
            max_in_flight,
            min_refill: 1,
            peer_tip: None,
            local_height: None,
        }
    }

    pub(super) fn stop_at_tip(max_in_flight: usize) -> Self {
        Self::new(PipelineMode::StopAtTip, max_in_flight)
    }

    pub(super) fn follow_tip(max_in_flight: usize) -> Self {
        Self::new(PipelineMode::FollowTip, max_in_flight)
    }

    pub(super) fn with_min_refill(mut self, min_refill: usize) -> Self {
        self.min_refill = min_refill.clamp(1, self.max_in_flight);
        self
    }

    pub(super) fn reset_after_intersect(&mut self, tip: &Tip) {
        self.peer_tip = Some(tip.1);
        self.local_height = None;
    }

    pub(super) fn set_local_height(&mut self, block_number: u64) {
        self.local_height = Some(block_number);
    }

    fn target_in_flight(&self, state: &State) -> usize {
        if !matches!(state, State::Idle | State::CanAwait) {
            return 0;
        }
        match self.mode {
            PipelineMode::StopAtTip => match (self.local_height, self.peer_tip) {
                (Some(local), Some(tip)) => {
                    let remaining = tip.saturating_sub(local);
                    usize::try_from(remaining)
                        .unwrap_or(self.max_in_flight)
                        .min(self.max_in_flight)
                }
                _ => 1,
            },
            PipelineMode::FollowTip => match (self.local_height, self.peer_tip) {
                (Some(local), Some(tip)) => {
                    let remaining = tip.saturating_sub(local);
                    usize::try_from(remaining)
                        .unwrap_or(self.max_in_flight)
                        .min(self.max_in_flight)
                        .max(1)
                }
                _ => 1,
            },
        }
    }

    fn record_response(&mut self, response: &NextResponse<HeaderContent>) {
        match response {
            NextResponse::RollForward(_, tip) => {
                self.peer_tip = Some(tip.1);
            }
            NextResponse::RollBackward(point, tip) => {
                self.peer_tip = Some(tip.1);
                if *point == tip.0 {
                    self.local_height = Some(tip.1);
                } else {
                    self.local_height = None;
                }
            }
            NextResponse::Await => {}
        }
    }

    pub(super) async fn next(
        &mut self,
        client: &mut PipelinedChainSyncClient,
    ) -> Result<Option<NextResponse<HeaderContent>>, ClientError> {
        let in_flight = client.in_flight();
        let target = self.target_in_flight(client.state());

        if in_flight == 0 && target == 0 {
            return match client.state() {
                State::Idle => Ok(None),
                _ => Err(ClientError::InvalidInbound),
            };
        }

        if client.can_pipeline_request_next() {
            let needed = target.saturating_sub(in_flight);
            let should_refill = needed > 0 && (in_flight == 0 || needed >= self.min_refill || in_flight <= target / 2);

            if should_refill {
                client.send_request_next_n(needed).await?;
            }
        }

        let response = client.recv_next().await?;
        self.record_response(&response);
        Ok(Some(response))
    }
}
