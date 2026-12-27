//! The link's client of one project's daemon.
//!
//! A project is a directory with a `.tether` in it, where its daemon's
//! socket and operator credential are. The link reads runs and their events
//! from the daemon and passes a paired device's answers, halts and resumes
//! to it with the operator credential, which is what lets it act on runs it
//! did not create.
//!
//! The connection is made when first needed and dropped on any failure, so
//! a daemon that was restarted is found again at the next call.

use std::path::{Path, PathBuf};

use anyhow::Context;
use sha2::{Digest, Sha256};
use tetherd::proto::tether_client::TetherClient;
use tetherd::proto::{
    AmendBudgetRequest, AmendBudgetResult, AskAnswer, Event, EventsRequest, ForkRequest,
    LaunchRequest, LaunchResult, ListRunsRequest, ResumeRequest, RunRef, RunSummary, SteerRequest,
    SteerResult,
};
use tonic::transport::Channel;
use tonic::{Code, Status, Streaming};

use crate::remote;

/// One directory the link serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    /// A stable name for the directory that does not give its path away:
    /// the first 16 hex digits of the SHA-256 of the path.
    pub id: String,
    /// The directory's own name.
    pub name: String,
    pub dir: PathBuf,
}

impl Project {
    /// The project in `dir`, which is made absolute first so the id does
    /// not depend on where the link was started.
    pub fn new(dir: &Path) -> anyhow::Result<Self> {
        let dir =
            std::path::absolute(dir).with_context(|| format!("cannot find {}", dir.display()))?;
        let digest = Sha256::digest(dir.to_string_lossy().as_bytes());
        let name = dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| dir.to_string_lossy().into_owned());
        Ok(Self {
            id: crate::store::hex(&digest[..8]),
            name,
            dir,
        })
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.join(tetherd::DEFAULT_SOCKET)
    }

    /// The project's policy file, which is where its `[[agent]]` tables
    /// are: `tether.toml` in the directory.
    pub fn config(&self) -> PathBuf {
        self.dir.join("tether.toml")
    }

    /// What a launch can start here, in file order. None for a project
    /// with no file, or one that does not parse: a launch from it is then
    /// refused by the daemon, which says what is wrong with it.
    pub fn agents(&self) -> Vec<remote::Agent> {
        let Ok(text) = std::fs::read_to_string(self.config()) else {
            return Vec::new();
        };
        let Ok(config) = tether_policy::PolicyConfig::from_toml(&text) else {
            return Vec::new();
        };
        config
            .agents
            .iter()
            .map(|agent| {
                let mut line = vec![agent.command.as_str()];
                line.extend(agent.args.iter().map(String::as_str));
                remote::Agent {
                    name: agent.name.clone(),
                    command: line.join(" "),
                }
            })
            .collect()
    }

    fn operator_file(&self) -> PathBuf {
        self.socket().with_file_name(tetherd::OPERATOR_FILE)
    }
}

/// Why a call to the daemon did not do what was asked, in the phone's terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: remote::error::Code,
    pub message: String,
}

impl Failure {
    pub fn offline(message: impl Into<String>) -> Self {
        Self {
            code: remote::error::Code::DaemonOffline,
            message: message.into(),
        }
    }
}

impl Failure {
    /// What a steering call that did not go through is to the phone: a run
    /// that cannot take it as it stands, or a limit or a step there is
    /// not, is `FAILED_PRECONDITION` with the daemon's words; anything
    /// else is what it is for every call.
    fn steering(status: &Status) -> Option<Self> {
        matches!(
            status.code(),
            Code::FailedPrecondition | Code::InvalidArgument | Code::OutOfRange
        )
        .then(|| Self {
            code: remote::error::Code::FailedPrecondition,
            message: status.message().to_owned(),
        })
    }
}

impl From<Status> for Failure {
    fn from(status: Status) -> Self {
        let code = match status.code() {
            Code::NotFound => remote::error::Code::NotFound,
            Code::Unavailable | Code::Cancelled | Code::DeadlineExceeded => {
                remote::error::Code::DaemonOffline
            }
            // The link's own credential was refused: nothing the phone did.
            Code::Unauthenticated | Code::PermissionDenied => remote::error::Code::DaemonOffline,
            _ => remote::error::Code::Unknown,
        };
        Self {
            code,
            message: status.message().to_owned(),
        }
    }
}

/// A client of one project's daemon.
pub struct Daemon {
    pub project: Project,
    client: Option<(TetherClient<Channel>, String)>,
}

impl Daemon {
    pub fn new(project: Project) -> Self {
        Self {
            project,
            client: None,
        }
    }

    /// The client and the operator credential, connecting if need be. The
    /// credential is read at each connect: a daemon writes a new one every
    /// time it starts.
    async fn connected(&mut self) -> Result<(&mut TetherClient<Channel>, &str), Failure> {
        if self.client.is_none() {
            let socket = self.project.socket();
            let channel = tetherd::channel(&socket)
                .await
                .map_err(|e| Failure::offline(format!("no daemon on {}: {e}", socket.display())))?;
            let file = self.project.operator_file();
            let token = std::fs::read_to_string(&file).map_err(|e| {
                Failure::offline(format!(
                    "cannot read the operator credential {}: {e}",
                    file.display()
                ))
            })?;
            self.client = Some((TetherClient::new(channel), token.trim().to_owned()));
        }
        match &mut self.client {
            Some((client, token)) => Ok((client, token.as_str())),
            None => Err(Failure::offline("no daemon")),
        }
    }

    /// Forgets the connection after a failure that says it is gone.
    fn note<T>(&mut self, result: Result<T, Status>) -> Result<T, Failure> {
        result.map_err(|status| {
            let failure = Failure::from(status);
            if failure.code == remote::error::Code::DaemonOffline {
                self.client = None;
            }
            failure
        })
    }

    pub async fn list_runs(&mut self) -> Result<Vec<RunSummary>, Failure> {
        let (client, _) = self.connected().await?;
        let result = client.list_runs(ListRunsRequest {}).await;
        Ok(self.note(result)?.into_inner().runs)
    }

    /// The run's events from `from_seq` on, for as long as it is running.
    /// `NotFound` is a run this daemon does not hold: read its trace.
    pub async fn events(
        &mut self,
        run_id: &str,
        from_seq: u64,
    ) -> Result<Streaming<Event>, Failure> {
        let (client, token) = self.connected().await?;
        let request = EventsRequest {
            run_id: run_id.to_owned(),
            from_seq,
        };
        let result = client.events(tetherd::as_operator(request, token)).await;
        Ok(self.note(result)?.into_inner())
    }

    pub async fn answer(&mut self, answer: AskAnswer) -> Result<(), Failure> {
        let (client, token) = self.connected().await?;
        let result = client.answer(tetherd::as_operator(answer, token)).await;
        self.note(result).map(|_| ())
    }

    pub async fn halt(&mut self, run_id: &str) -> Result<(), Failure> {
        let (client, token) = self.connected().await?;
        let request = RunRef {
            run_id: run_id.to_owned(),
        };
        let result = client.halt(tetherd::as_operator(request, token)).await;
        self.note(result).map(|_| ())
    }

    pub async fn resume(
        &mut self,
        run_id: &str,
        answer: Option<AskAnswer>,
    ) -> Result<RunSummary, Failure> {
        let (client, token) = self.connected().await?;
        let request = ResumeRequest {
            run_id: run_id.to_owned(),
            answer,
        };
        let result = client.resume(tetherd::as_operator(request, token)).await;
        Ok(self.note(result)?.into_inner())
    }

    /// As [`Daemon::note`], for a steering call.
    fn note_steering<T>(&mut self, result: Result<T, Status>) -> Result<T, Failure> {
        match result {
            Err(status) => match Failure::steering(&status) {
                Some(failure) => Err(failure),
                None => self.note(Err(status)),
            },
            ok => self.note(ok),
        }
    }

    /// Posts a note to the run's agent, as the device that signed it.
    pub async fn steer(&mut self, request: SteerRequest) -> Result<SteerResult, Failure> {
        let (client, token) = self.connected().await?;
        let result = client.steer(tetherd::as_operator(request, token)).await;
        Ok(self.note_steering(result)?.into_inner())
    }

    pub async fn amend_budget(
        &mut self,
        request: AmendBudgetRequest,
    ) -> Result<AmendBudgetResult, Failure> {
        let (client, token) = self.connected().await?;
        let result = client
            .amend_budget(tetherd::as_operator(request, token))
            .await;
        Ok(self.note_steering(result)?.into_inner())
    }

    /// Launches an agent of the project's file; the result has the new
    /// run's summary, whether its policy allowed the launch or not.
    pub async fn launch(&mut self, request: LaunchRequest) -> Result<LaunchResult, Failure> {
        let (client, token) = self.connected().await?;
        let result = client.launch(tetherd::as_operator(request, token)).await;
        if let Err(status) = &result {
            if status.code() == Code::Unimplemented {
                return Err(Failure {
                    code: remote::error::Code::Unsupported,
                    message: "this project's daemon is from before launch specs. Stop it, and \
                              the next `tether run` or `tether launch` starts one that has them"
                        .to_owned(),
                });
            }
        }
        Ok(self.note_steering(result)?.into_inner())
    }

    /// Forks a run; the summary is the new run's.
    pub async fn fork(&mut self, request: ForkRequest) -> Result<RunSummary, Failure> {
        let (client, token) = self.connected().await?;
        let result = client.fork(tetherd::as_operator(request, token)).await;
        Ok(self.note_steering(result)?.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_projects_id_is_stable_and_does_not_hold_its_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("my-agent");
        let project = Project::new(&path).expect("project");
        assert_eq!(project.name, "my-agent");
        assert_eq!(project.id.len(), 16);
        assert!(!project.id.contains("my-agent"));
        assert_eq!(Project::new(&path).expect("again").id, project.id);
        assert_ne!(Project::new(dir.path()).expect("another").id, project.id);
        assert!(project.socket().ends_with(".tether/tetherd.sock"));
        assert!(project.operator_file().ends_with(".tether/operator.token"));
    }

    #[tokio::test]
    async fn a_project_with_no_daemon_is_offline_and_not_an_error_to_stop_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut daemon = Daemon::new(Project::new(dir.path()).expect("project"));
        let failure = daemon.list_runs().await.expect_err("no daemon");
        assert_eq!(failure.code, remote::error::Code::DaemonOffline);
    }
}
