use anyhow::{Context, Result, bail};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use tokio::sync::{mpsc, oneshot};

/// PTY-backed transport. v1 supports only local processes; future Docker/SSH
/// transports will sit alongside this struct (or behind a Transport trait once
/// there is more than one implementation worth abstracting over).
pub struct LocalPty {
    pub master: Box<dyn MasterPty + Send>,
    pub output_rx: mpsc::Receiver<std::io::Result<Vec<u8>>>,
    pub input_tx: mpsc::Sender<Vec<u8>>,
    pub exit_rx: oneshot::Receiver<Option<i32>>,
}

impl LocalPty {
    pub fn spawn(cmd: Vec<String>, cwd: Option<String>) -> Result<Self> {
        if cmd.is_empty() {
            bail!("empty command");
        }
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("openpty")?;

        let mut builder = CommandBuilder::new(&cmd[0]);
        builder.args(&cmd[1..]);
        if let Some(c) = cwd {
            builder.cwd(c);
        }
        let mut child = pair.slave.spawn_command(builder).context("spawn command")?;
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().context("clone reader")?;
        let (out_tx, output_rx) = mpsc::channel::<std::io::Result<Vec<u8>>>(64);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if out_tx.blocking_send(Ok(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = out_tx.blocking_send(Err(e));
                        break;
                    }
                }
            }
        });

        let mut writer = pair.master.take_writer().context("take_writer")?;
        let (input_tx, mut in_rx) = mpsc::channel::<Vec<u8>>(64);
        std::thread::spawn(move || {
            while let Some(bytes) = in_rx.blocking_recv() {
                if writer.write_all(&bytes).is_err() {
                    break;
                }
                let _ = writer.flush();
            }
        });

        let (exit_tx, exit_rx) = oneshot::channel::<Option<i32>>();
        std::thread::spawn(move || {
            let exit = child.wait().ok().map(|s| s.exit_code() as i32);
            let _ = exit_tx.send(exit);
        });

        Ok(LocalPty {
            master: pair.master,
            output_rx,
            input_tx,
            exit_rx,
        })
    }
}
