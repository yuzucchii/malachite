//! Schedules in [`super::MockSource`]'s fake sub-zero (docs/specs/agentic-ui.md
//! Part 4): an in-memory list with the real checks (cron, duplicates) and the
//! same events. Nothing ever runs; `next_run_ms` is computed in UTC.

use super::{Db, MockInner, rpc_err};
use mlc_protocol::cron::{CivilTime, CronExpr};
use mlc_protocol::schedule::*;
use mlc_protocol::subzero::*;
use mlc_protocol::*;

#[derive(Default)]
pub(super) struct MockSchedules {
    list: Vec<Schedule>,
    next_id: u64,
}

fn next_run(cron: &str, enabled: bool) -> Option<Millis> {
    let expr = CronExpr::parse(cron).ok()?;
    let now = CivilTime::from_unix((now_ms() / 1000) as i64, 0);
    enabled.then(|| expr.next_after(&now)).flatten().map(|t| t.to_unix(0) as u64 * 1000)
}

impl MockInner {
    /// Answer one of the schedule requests.
    pub(super) fn handle_schedule(&self, db: &mut Db, request: SzRequest) -> Result<SzResponse, String> {
        let book = &mut db.sz.schedules;
        let missing = |id: ScheduleId| rpc_err(ErrorCode::NotFound, format!("schedule {id} not found"));
        Ok(match request {
            SzRequest::ScheduleAdd { schedule: new } => {
                new.validate().map_err(|e| rpc_err(ErrorCode::BadRequest, format!("invalid schedule: {e}")))?;
                if let Some(s) = book.list.iter().find(|s| s.same_job(&new)) {
                    return Err(rpc_err(
                        ErrorCode::Conflict,
                        format!("schedule {} (\"{}\") already runs this command at these times for the same target", s.id, s.label),
                    ));
                }
                book.next_id = book.next_id.max(book.list.iter().map(|s| s.id.0).max().unwrap_or(0)) + 1;
                let s = Schedule {
                    id: ScheduleId(book.next_id),
                    next_run_ms: next_run(&new.cron, true),
                    cron: new.cron.split_whitespace().collect::<Vec<_>>().join(" "),
                    command: new.command.trim().to_string(),
                    target: new.target,
                    label: new.label.trim().to_string(),
                    enabled: true,
                    created_ms: now_ms(),
                    last_run_ms: None,
                    last_status: None,
                    once_at_ms: None,
                    when_text: None,
                };
                book.list.push(s.clone());
                self.sz_emit(SzEvent::ScheduleChanged(s.clone()));
                SzResponse::Schedule(s)
            }
            SzRequest::ScheduleList => SzResponse::Schedules(book.list.clone()),
            SzRequest::ScheduleRemove { id } => {
                let i = book.list.iter().position(|s| s.id == id).ok_or_else(|| missing(id))?;
                book.list.remove(i);
                self.sz_emit(SzEvent::ScheduleRemoved { id });
                SzResponse::Ok
            }
            SzRequest::SchedulePause { id } | SzRequest::ScheduleResume { id } => {
                let on = matches!(request, SzRequest::ScheduleResume { .. });
                let s = book.list.iter_mut().find(|s| s.id == id).ok_or_else(|| missing(id))?;
                s.enabled = on;
                s.next_run_ms = next_run(&s.cron, on);
                let s = s.clone();
                self.sz_emit(SzEvent::ScheduleChanged(s.clone()));
                SzResponse::Schedule(s)
            }
            SzRequest::ScheduleUndelivered => SzResponse::ScheduleRuns(vec![]),
            SzRequest::ScheduleDelivered { .. } => SzResponse::Ok,
            other => return Err(rpc_err(ErrorCode::BadRequest, format!("not a schedule request: {other:?}"))),
        })
    }
}
