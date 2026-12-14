use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use tokio::{sync::mpsc, task::JoinHandle, time::sleep};

use crate::{
    ipc::{receive_json, send_json},
    runner_protocol::{RunnerRequest, RunnerResponse, RunnerStatus},
};

const RECONNECT_DELAY: Duration = Duration::from_millis(250);

pub(super) enum RunnerUpdate {
    Status {
        name: String,
        generation: u64,
        status: Box<RunnerStatus>,
    },
    Unavailable {
        name: String,
        generation: u64,
        error: String,
    },
}

pub(super) fn spawn(
    socket: PathBuf,
    name: String,
    generation: u64,
    updates: mpsc::Sender<RunnerUpdate>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match watch_once(&socket, &name, generation, &updates).await {
                WatchEnd::ChannelClosed => return,
                WatchEnd::Disconnected(error) => {
                    if updates
                        .send(RunnerUpdate::Unavailable {
                            name: name.clone(),
                            generation,
                            error,
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                    sleep(RECONNECT_DELAY).await;
                }
            }
        }
    })
}

enum WatchEnd {
    ChannelClosed,
    Disconnected(String),
}

async fn watch_once(
    socket: &Path,
    name: &str,
    generation: u64,
    updates: &mpsc::Sender<RunnerUpdate>,
) -> WatchEnd {
    let mut frame = match crate::runner_protocol::connect(socket, name).await {
        Ok(frame) => frame,
        Err(error) => return WatchEnd::Disconnected(error.to_string()),
    };
    if let Err(error) = send_json(&mut frame, &RunnerRequest::WatchStatus).await {
        return WatchEnd::Disconnected(error.to_string());
    }
    loop {
        match receive_json::<RunnerResponse>(&mut frame).await {
            Ok(RunnerResponse::Status { status }) => {
                if updates
                    .send(RunnerUpdate::Status {
                        name: name.to_owned(),
                        generation,
                        status: Box::new(status),
                    })
                    .await
                    .is_err()
                {
                    return WatchEnd::ChannelClosed;
                }
            }
            Ok(response) => {
                return WatchEnd::Disconnected(format!(
                    "unexpected runner watch response: {response:?}"
                ));
            }
            Err(error) => return WatchEnd::Disconnected(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::RestartPolicy,
        ipc::{framed, receive_json, send_json},
        runner_protocol::{RUNNER_PROTOCOL_VERSION, RunnerServiceState},
    };
    use tempfile::tempdir;
    use tokio::{net::UnixListener, time::timeout};

    fn stopped_status() -> RunnerStatus {
        RunnerStatus {
            manually_stopped: false,
            name: "api".to_owned(),
            runner_pid: 42,
            state: RunnerServiceState::Stopped,
            pid: None,
            pid_start_time: None,
            tty: false,
            restart: RestartPolicy::Never,
            persist_logs: false,
            attach_active: false,
            output_tail: String::new(),
            recent_failures: 0,
            window_seconds: 60,
            latest_log: None,
            spec: None,
        }
    }

    async fn handshake(stream: tokio::net::UnixStream) -> crate::ipc::Frame {
        let mut frame = framed(stream);
        assert!(matches!(
            receive_json::<RunnerRequest>(&mut frame)
                .await
                .expect("runner hello"),
            RunnerRequest::Hello { version, ref name }
                if version == RUNNER_PROTOCOL_VERSION && name == "api"
        ));
        send_json(
            &mut frame,
            &RunnerResponse::Hello {
                version: RUNNER_PROTOCOL_VERSION,
                name: "api".to_owned(),
            },
        )
        .await
        .expect("hello response");
        frame
    }

    #[tokio::test]
    async fn reports_unavailable_and_reconnects_after_watch_disconnect() {
        let directory = tempdir().expect("tempdir");
        let socket = directory.path().join("runner.sock");
        let listener = UnixListener::bind(&socket).expect("bind fake runner");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("first watch");
            let mut frame = handshake(stream).await;
            assert!(matches!(
                receive_json::<RunnerRequest>(&mut frame).await.unwrap(),
                RunnerRequest::WatchStatus
            ));
            send_json(
                &mut frame,
                &RunnerResponse::Status {
                    status: stopped_status(),
                },
            )
            .await
            .unwrap();
            drop(frame);

            let (stream, _) = listener.accept().await.expect("reconnect watch");
            let mut frame = handshake(stream).await;
            assert!(matches!(
                receive_json::<RunnerRequest>(&mut frame).await.unwrap(),
                RunnerRequest::WatchStatus
            ));
            let mut running = stopped_status();
            running.state = RunnerServiceState::Running;
            running.pid = Some(99);
            send_json(&mut frame, &RunnerResponse::Status { status: running })
                .await
                .unwrap();
            let _ = receive_json::<RunnerRequest>(&mut frame).await;
        });

        let (updates, mut receiver) = mpsc::channel(4);
        let watcher = spawn(socket, "api".to_owned(), 9, updates);
        assert!(matches!(
            timeout(Duration::from_secs(2), receiver.recv())
                .await
                .unwrap()
                .unwrap(),
            RunnerUpdate::Status { ref status, .. }
                if matches!(status.state, RunnerServiceState::Stopped)
        ));
        assert!(matches!(
            timeout(Duration::from_secs(2), receiver.recv())
                .await
                .unwrap()
                .unwrap(),
            RunnerUpdate::Unavailable { generation: 9, .. }
        ));
        assert!(matches!(
            timeout(Duration::from_secs(2), receiver.recv())
                .await
                .unwrap()
                .unwrap(),
            RunnerUpdate::Status {
                generation: 9,
                ref status,
                ..
            } if matches!(status.state, RunnerServiceState::Running) && status.pid == Some(99)
        ));

        watcher.abort();
        server.await.expect("fake runner task");
    }
}
