use russh::client::Msg;
use russh::{Channel, ChannelMsg};
use tokio::sync::mpsc;

/// Output from the remote shell, forwarded to the terminal widget.
#[derive(Debug)]
pub enum ShellEvent {
    Data(Vec<u8>),
    Exit(Option<u32>),
    Closed,
}

enum Command {
    Input(Vec<u8>),
    Resize { cols: u32, rows: u32 },
    Close,
}

/// Handle to an interactive shell. Cheap to clone; all clones talk to the
/// same channel, which is driven by a task on the tokio runtime.
#[derive(Clone)]
pub struct ShellChannel {
    commands: mpsc::UnboundedSender<Command>,
}

impl ShellChannel {
    /// Start driving `channel` on the current tokio runtime. Returns the
    /// handle plus the stream of output events for the terminal widget.
    pub(crate) fn spawn(channel: Channel<Msg>) -> (Self, mpsc::UnboundedReceiver<ShellEvent>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        tokio::spawn(drive(channel, cmd_rx, ev_tx));
        (Self { commands: cmd_tx }, ev_rx)
    }

    pub fn write(&self, bytes: impl Into<Vec<u8>>) {
        let _ = self.commands.send(Command::Input(bytes.into()));
    }

    pub fn resize(&self, cols: u32, rows: u32) {
        let _ = self.commands.send(Command::Resize { cols, rows });
    }

    pub fn close(&self) {
        let _ = self.commands.send(Command::Close);
    }
}

async fn drive(
    mut channel: Channel<Msg>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: mpsc::UnboundedSender<ShellEvent>,
) {
    let emit = |ev| {
        let _ = events.send(ev);
    };
    loop {
        tokio::select! {
            msg = channel.wait() => match msg {
                Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                    emit(ShellEvent::Data(data.to_vec()));
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => emit(ShellEvent::Exit(Some(exit_status))),
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                    emit(ShellEvent::Closed);
                    break;
                }
                Some(_) => {}
            },
            cmd = commands.recv() => match cmd {
                Some(Command::Input(bytes)) => {
                    if channel.data(&bytes[..]).await.is_err() { break; }
                }
                Some(Command::Resize { cols, rows }) => {
                    let _ = channel.window_change(cols, rows, 0, 0).await;
                }
                Some(Command::Close) | None => {
                    let _ = channel.close().await;
                    break;
                }
            },
        }
    }
}
