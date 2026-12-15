//! The requests a tasks pane sends: the list it opens with, one task's
//! detail, and the stop and move actions on a row.

use super::*;

impl Server {
    /// Route the four requests a tasks pane sends, grouped so the query
    /// router names the pane once instead of every row action it offers.
    pub(super) async fn dispatch_background(
        &mut self,
        io: &mut FrameCarrier,
        req_id: RequestId,
        payload: FrontendRequest,
    ) -> Result<(), ProtocolError> {
        match payload {
            FrontendRequest::ListBackgroundTasks => self.dispatch_background_list(io, req_id).await,
            FrontendRequest::BackgroundTaskDetail { id } => {
                self.dispatch_background_detail(io, req_id, id).await
            }
            FrontendRequest::KillBackgroundTask { id } => {
                self.dispatch_background_kill(io, req_id, id).await
            }
            FrontendRequest::DetachBackgroundTask { id } => {
                self.dispatch_detach(io, req_id, id).await
            }
            _ => {
                let payload = ResponsePayload::Error(ProtocolError::new(
                    ErrorCategory::InvalidRequest,
                    "request is not a tasks pane request",
                    false,
                ));
                self.send_response(io, req_id, payload).await
            }
        }
    }

    /// Answer the list a tasks pane opens with. A host assembled without a
    /// registry answers an empty list rather than an error, because no command
    /// can be running on it.
    pub(super) async fn dispatch_background_list(
        &mut self,
        io: &mut FrameCarrier,
        req_id: RequestId,
    ) -> Result<(), ProtocolError> {
        let payload = match self.background_tasks.as_ref() {
            Some(tasks) => ResponsePayload::BackgroundTasks(tasks.list()),
            None => ResponsePayload::BackgroundTasks(Vec::new()),
        };
        self.send_response(io, req_id, payload).await
    }

    /// Answer one task's record for the detail view. A number the host does
    /// not hold is an error, because the caller reads a task it believes is
    /// running here.
    pub(super) async fn dispatch_background_detail(
        &mut self,
        io: &mut FrameCarrier,
        req_id: RequestId,
        id: BackgroundTaskId,
    ) -> Result<(), ProtocolError> {
        let payload = self
            .background_tasks
            .as_ref()
            .and_then(|tasks| tasks.detail(id))
            .map_or_else(|| unknown_task(id), ResponsePayload::BackgroundTaskDetail);
        self.send_response(io, req_id, payload).await
    }

    /// Stop a running task. The host kills the command's process group, so the
    /// processes it started end with it. A number the host does not hold and a
    /// task that already ended are different refusals: the first names a task
    /// the host never had, and the second one it has nothing left to stop.
    pub(super) async fn dispatch_background_kill(
        &mut self,
        io: &mut FrameCarrier,
        req_id: RequestId,
        id: BackgroundTaskId,
    ) -> Result<(), ProtocolError> {
        let payload = match self.background_tasks.as_ref() {
            Some(tasks) if tasks.kill(id) => ResponsePayload::Ack,
            Some(tasks) if tasks.detail(id).is_some() => {
                ResponsePayload::Error(ProtocolError::new(
                    ErrorCategory::InvalidRequest,
                    format!("background task {} is not running", id.label()),
                    false,
                ))
            }
            _ => unknown_task(id),
        };
        self.send_response(io, req_id, payload).await
    }

    /// Move a waiting command to the background. The tool call that waits on
    /// it completes the move, so an acknowledgement means the row was waiting
    /// when the request landed, not that the move already happened.
    pub(super) async fn dispatch_detach(
        &mut self,
        io: &mut FrameCarrier,
        req_id: RequestId,
        id: BackgroundTaskId,
    ) -> Result<(), ProtocolError> {
        let payload = match self.background_tasks.as_ref() {
            Some(tasks) if tasks.request_detach(id) => ResponsePayload::Ack,
            Some(tasks) if tasks.detail(id).is_some() => {
                ResponsePayload::Error(ProtocolError::new(
                    ErrorCategory::InvalidRequest,
                    format!(
                        "background task {} is not waiting in the foreground",
                        id.label()
                    ),
                    false,
                ))
            }
            _ => unknown_task(id),
        };
        self.send_response(io, req_id, payload).await
    }
}
