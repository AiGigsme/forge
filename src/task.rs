use crate::command::CommandRequest;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentTaskState {
    Idle,
    Running,
    AwaitingEditReview,
    AwaitingCommandApproval,
    Verifying,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug)]
pub struct AgentTask {
    generation: u64,
    state: AgentTaskState,
    pending_command: Option<CommandRequest>,
    resume_after_command: bool,
}

impl Default for AgentTask {
    fn default() -> Self {
        Self {
            generation: 0,
            state: AgentTaskState::Idle,
            pending_command: None,
            resume_after_command: false,
        }
    }
}

impl AgentTask {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn state(&self) -> AgentTaskState {
        self.state
    }

    pub fn pending_command(&self) -> Option<&CommandRequest> {
        self.pending_command.as_ref()
    }

    pub fn resume_after_command(&self) -> bool {
        self.resume_after_command
    }

    /// Start a new workspace/session without resetting the monotonic counter.
    /// Delayed events from the previous session can therefore never match a
    /// future generation by ABA reuse.
    pub fn reset_session(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.state = AgentTaskState::Idle;
        self.pending_command = None;
        self.resume_after_command = false;
    }

    pub fn begin_agent(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.state = AgentTaskState::Running;
        self.pending_command = None;
        self.resume_after_command = false;
        self.generation
    }

    pub fn note_proposal(&mut self) {
        self.state = AgentTaskState::AwaitingEditReview;
    }

    pub fn note_command_request(&mut self, request: CommandRequest, resume: bool) {
        self.state = AgentTaskState::AwaitingCommandApproval;
        self.pending_command = Some(request);
        self.resume_after_command = resume;
    }

    pub fn finish_agent(&mut self, has_proposals: bool) {
        self.state = if self.pending_command.is_some() {
            AgentTaskState::AwaitingCommandApproval
        } else if has_proposals {
            AgentTaskState::AwaitingEditReview
        } else {
            AgentTaskState::Completed
        };
    }

    pub fn approve_command(&mut self) -> Option<CommandRequest> {
        let request = self.pending_command.clone()?;
        self.generation = self.generation.wrapping_add(1);
        self.state = AgentTaskState::Verifying;
        Some(request)
    }

    pub fn reject_command(&mut self) -> Option<CommandRequest> {
        let request = self.pending_command.take()?;
        self.state = AgentTaskState::Completed;
        Some(request)
    }

    pub fn complete_command(&mut self) {
        self.state = AgentTaskState::Completed;
        self.pending_command = None;
    }

    pub fn fail(&mut self) {
        self.state = AgentTaskState::Failed;
    }

    pub fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.state = AgentTaskState::Cancelled;
        self.pending_command = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn verification_transitions_are_explicit_and_generation_scoped() {
        let mut task = AgentTask::default();
        let first = task.begin_agent();
        assert_eq!(task.state(), AgentTaskState::Running);
        task.note_command_request(CommandRequest::cargo_check(Path::new(".")), true);
        assert_eq!(task.state(), AgentTaskState::AwaitingCommandApproval);
        task.finish_agent(false);
        assert_eq!(task.state(), AgentTaskState::AwaitingCommandApproval);

        let command_generation = task.approve_command().unwrap();
        assert!(command_generation.command_line().contains("cargo check"));
        assert_ne!(first, task.generation());
        assert_eq!(task.state(), AgentTaskState::Verifying);
        task.complete_command();
        assert_eq!(task.state(), AgentTaskState::Completed);
        assert!(task.resume_after_command());
    }

    #[test]
    fn workspace_reset_never_reuses_generations() {
        let mut task = AgentTask::default();
        let old = task.begin_agent();
        task.note_command_request(CommandRequest::cargo_check(Path::new(".")), true);
        task.reset_session();
        assert!(task.generation() > old);
        assert_eq!(task.state(), AgentTaskState::Idle);
        assert!(task.pending_command().is_none());
        let next = task.begin_agent();
        assert!(next > old);
        assert_ne!(next, old);
    }

    #[test]
    fn edit_review_wins_over_plain_completion_and_cancel_invalidates_events() {
        let mut task = AgentTask::default();
        let generation = task.begin_agent();
        task.note_proposal();
        task.finish_agent(true);
        assert_eq!(task.state(), AgentTaskState::AwaitingEditReview);
        task.cancel();
        assert_ne!(generation, task.generation());
        assert_eq!(task.state(), AgentTaskState::Cancelled);
        assert!(task.pending_command().is_none());
    }
}
