//! Typed helpers for the agentic-UI requests (docs/specs/agentic-ui.md):
//! agent lifecycle, posting with mentions, attachments and schedules.
//! Schedules go to sub-zero: through mlcd's proxy on [`Client`], directly on [`SzClient`].

use crate::subzero::SzClient;
use crate::{Client, ClientError, Result};
use mlc_protocol::schedule::{NewSchedule, Schedule, ScheduleId, ScheduleRun};
use mlc_protocol::subzero::{SzRequest, SzResponse};
use mlc_protocol::*;
use std::path::PathBuf;

fn unexpected<T>(r: Response) -> Result<T> { Err(ClientError::Unexpected(Box::new(r))) }

fn sz_unexpected<T>(r: SzResponse) -> Result<T> { Err(ClientError::Unexpected(Box::new(Response::Subzero(r)))) }

fn schedule(r: SzResponse) -> Result<Schedule> {
    match r {
        SzResponse::Schedule(s) => Ok(s),
        other => sz_unexpected(other),
    }
}

fn schedules(r: SzResponse) -> Result<Vec<Schedule>> {
    match r {
        SzResponse::Schedules(v) => Ok(v),
        other => sz_unexpected(other),
    }
}

fn ok(r: SzResponse) -> Result<()> {
    match r {
        SzResponse::Ok => Ok(()),
        other => sz_unexpected(other),
    }
}

impl Client {
    /// `AgentOn`: bring an agent online; `deliver` a message that mentioned it while offline.
    pub async fn agent_on(&self, agent: impl Into<AgentRef>, deliver: Option<MessageId>) -> Result<AgentSwitch> {
        match self.call(Request::AgentOn { agent: agent.into(), deliver }).await? {
            Response::AgentSwitched(s) => Ok(s),
            other => unexpected(other),
        }
    }

    /// `AgentOff`. Without `confirm_busy`, a busy agent answers `SwitchOutcome::NeedsConfirm`.
    pub async fn agent_off(&self, agent: impl Into<AgentRef>, confirm_busy: bool) -> Result<AgentSwitch> {
        match self.call(Request::AgentOff { agent: agent.into(), confirm_busy }).await? {
            Response::AgentSwitched(s) => Ok(s),
            other => unexpected(other),
        }
    }

    /// `AgentStatus`: agents with lifecycle state and current task.
    pub async fn agent_status(&self, category: Option<CategoryId>) -> Result<Vec<AgentStatusEntry>> {
        match self.call(Request::AgentStatus { category }).await? {
            Response::AgentStatuses(v) => Ok(v),
            other => unexpected(other),
        }
    }

    /// `PostMessage`: post as the human, with mention outcomes and routing.
    pub async fn post_message(&self, room: Room, text: impl Into<String>, attachments: Vec<AttachmentId>) -> Result<PostResult> {
        match self.call(Request::PostMessage { room, text: text.into(), attachments }).await? {
            Response::Posted(p) => Ok(p),
            other => unexpected(other),
        }
    }

    /// `AddAttachment`: store a file (or pasted bytes) to attach.
    pub async fn add_attachment(&self, category: CategoryId, source: AttachmentSource) -> Result<Attachment> {
        match self.call(Request::AddAttachment { category, source }).await? {
            Response::Attachment(a) => Ok(a),
            other => unexpected(other),
        }
    }

    /// `ReadAttachment`: path and size of the stored content.
    pub async fn read_attachment(&self, id: AttachmentId) -> Result<(PathBuf, u64)> {
        match self.call(Request::ReadAttachment { id }).await? {
            Response::AttachmentFile { path, size } => Ok((path, size)),
            other => unexpected(other),
        }
    }

    /// A sub-zero request through mlcd's proxy.
    pub async fn subzero(&self, request: SzRequest) -> Result<SzResponse> {
        match self.call(Request::Subzero { request }).await? {
            Response::Subzero(r) => Ok(r),
            other => unexpected(other),
        }
    }

    pub async fn schedule_add(&self, new: NewSchedule) -> Result<Schedule> {
        schedule(self.subzero(SzRequest::ScheduleAdd { schedule: new }).await?)
    }
    pub async fn schedule_list(&self) -> Result<Vec<Schedule>> { schedules(self.subzero(SzRequest::ScheduleList).await?) }
    pub async fn schedule_remove(&self, id: ScheduleId) -> Result<()> { ok(self.subzero(SzRequest::ScheduleRemove { id }).await?) }
    pub async fn schedule_pause(&self, id: ScheduleId) -> Result<Schedule> {
        schedule(self.subzero(SzRequest::SchedulePause { id }).await?)
    }
    pub async fn schedule_resume(&self, id: ScheduleId) -> Result<Schedule> {
        schedule(self.subzero(SzRequest::ScheduleResume { id }).await?)
    }
}

impl SzClient {
    pub async fn schedule_add(&self, new: NewSchedule) -> Result<Schedule> {
        schedule(self.call(SzRequest::ScheduleAdd { schedule: new }).await?)
    }
    pub async fn schedule_list(&self) -> Result<Vec<Schedule>> { schedules(self.call(SzRequest::ScheduleList).await?) }
    pub async fn schedule_remove(&self, id: ScheduleId) -> Result<()> { ok(self.call(SzRequest::ScheduleRemove { id }).await?) }
    pub async fn schedule_pause(&self, id: ScheduleId) -> Result<Schedule> { schedule(self.call(SzRequest::SchedulePause { id }).await?) }
    pub async fn schedule_resume(&self, id: ScheduleId) -> Result<Schedule> {
        schedule(self.call(SzRequest::ScheduleResume { id }).await?)
    }
    /// Fired runs not acknowledged yet (mlcd, after connecting).
    pub async fn schedule_undelivered(&self) -> Result<Vec<ScheduleRun>> {
        match self.call(SzRequest::ScheduleUndelivered).await? {
            SzResponse::ScheduleRuns(v) => Ok(v),
            other => sz_unexpected(other),
        }
    }
    /// Acknowledge every run with `seq <= upto`.
    pub async fn schedule_delivered(&self, upto: u64) -> Result<()> { ok(self.call(SzRequest::ScheduleDelivered { upto }).await?) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::wire;
    use tokio::net::UnixStream;

    /// Fake mlcd: `Hello`, then answers `AgentStatus` and proxied `ScheduleList`; anything else is an error.
    async fn fake_daemon(stream: UnixStream) {
        let (mut rd, mut wr) = stream.into_split();
        while let Ok(Some(frame)) = wire::read_frame::<_, ClientFrame>(&mut rd).await {
            let result = match frame.request {
                Request::Hello { .. } => Ok(Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "test".into(), build: None }),
                Request::AgentStatus { .. } => Ok(Response::AgentStatuses(vec![])),
                Request::Subzero { request: SzRequest::ScheduleList } => Ok(Response::Subzero(SzResponse::Schedules(vec![]))),
                Request::Subzero { request: SzRequest::ScheduleRemove { .. } } => Ok(Response::Subzero(SzResponse::Schedules(vec![]))),
                _ => Err(RpcError::bad_request("not available yet")),
            };
            if wire::write_frame(&mut wr, &ServerFrame::Response { id: frame.id, result }).await.is_err() {
                break;
            }
        }
    }

    #[tokio::test]
    async fn helpers_map_responses() {
        let (a, b) = UnixStream::pair().unwrap();
        tokio::spawn(fake_daemon(b));
        let c = Client::from_stream(a, "test").await.unwrap();
        assert!(c.agent_status(None).await.unwrap().is_empty());
        assert!(c.schedule_list().await.unwrap().is_empty());
        // A wrong answer is reported, not misread.
        assert!(matches!(c.schedule_remove(ScheduleId(1)).await, Err(ClientError::Unexpected(_))));
        // A stubbed request surfaces the daemon's error.
        let e = c.agent_on(AgentId::new(), None).await.unwrap_err();
        assert!(e.to_string().contains("not available yet"), "{e}");
    }
}
