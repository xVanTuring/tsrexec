use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use russh::server::Handle;
use russh::{ChannelId, Sig};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::server::SharedConfig;

#[derive(Debug, Clone)]
pub enum CommandSpec {
    Exec(String),
    Shell,
}

#[derive(Debug, Clone)]
pub struct PtyConfig {
    pub term: String,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug)]
pub enum SessionCtl {
    Data(Vec<u8>),
    Eof,
    WindowChange { cols: u16, rows: u16 },
    Signal(i32),
    Close,
}

pub fn map_signal(sig: &Sig) -> i32 {
    match sig {
        Sig::ABRT => libc::SIGABRT,
        Sig::ALRM => libc::SIGALRM,
        Sig::FPE => libc::SIGFPE,
        Sig::HUP => libc::SIGHUP,
        Sig::ILL => libc::SIGILL,
        Sig::INT => libc::SIGINT,
        Sig::KILL => libc::SIGKILL,
        Sig::PIPE => libc::SIGPIPE,
        Sig::QUIT => libc::SIGQUIT,
        Sig::SEGV => libc::SIGSEGV,
        Sig::TERM => libc::SIGTERM,
        Sig::USR1 => libc::SIGUSR1,
        Sig::Custom(name) => match name.as_str() {
            "USR2" => libc::SIGUSR2,
            _ => libc::SIGTERM,
        },
    }
}

pub async fn run_session(
    handle: Handle,
    channel: ChannelId,
    shared: Arc<SharedConfig>,
    spec: CommandSpec,
    pty: Option<PtyConfig>,
    envs: Vec<(String, String)>,
    ctl_rx: mpsc::Receiver<SessionCtl>,
) {
    let result = match pty {
        Some(pty) => {
            run_pty_session(
                handle.clone(),
                channel,
                &shared.shell,
                &spec,
                pty,
                &envs,
                ctl_rx,
            )
            .await
        }
        None => {
            run_pipe_session(handle.clone(), channel, &shared.shell, &spec, &envs, ctl_rx).await
        }
    };

    if let Err(e) = result {
        tracing::error!(channel = ?channel, error = %e, "启动会话失败");
        let _ = handle
            .extended_data(channel, 1, format!("tsrexec: {e}\r\n").into_bytes())
            .await;
        finish(&handle, channel, 127).await;
    }
}

fn build_command(shell: &Path, spec: &CommandSpec, envs: &[(String, String)]) -> Command {
    let mut cmd = Command::new(shell);
    match spec {
        CommandSpec::Exec(line) => {
            cmd.arg("-c").arg(line);
        }
        CommandSpec::Shell => {
            cmd.arg("-l");
        }
    }
    for (name, value) in envs {
        cmd.env(name, value);
    }
    cmd
}

async fn finish(handle: &Handle, channel: ChannelId, code: u32) {
    let _ = handle.exit_status_request(channel, code).await;
    let _ = handle.eof(channel).await;
    let _ = handle.close(channel).await;
}

fn exit_code(status: io::Result<ExitStatus>) -> u32 {
    match status {
        Ok(status) => match status.code() {
            Some(code) => code as u32,
            None => 128 + status.signal().unwrap_or(0) as u32,
        },
        Err(_) => 255,
    }
}

fn kill_group(pid: u32, sig: i32) {
    if pid != 0 {
        // 子进程的 pgid == pid（PTY 用 setsid，管道用 process_group(0)）
        unsafe {
            libc::kill(-(pid as i32), sig);
        }
    }
}

fn set_nonblocking(fd: &std::fs::File) -> io::Result<()> {
    let raw = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 用非弃用的 `AsyncFd::register`（同时注册 READABLE|WRITABLE）包装 PTY master fd。
fn register_async(file: std::fs::File) -> io::Result<AsyncFd<std::fs::File>> {
    // SAFETY: 传入的 fd 是本次调用独占的 master dup（`File` 所有权一并交给 AsyncFd），
    // 在 AsyncFd 生命周期内不会被关闭、替换或与其他 AsyncFd 共用同一个 fd 号。
    unsafe { AsyncFd::register(file) }.map_err(io::Error::from)
}

fn set_winsize(fd: &std::fs::File, cols: u16, rows: u16) {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ, &ws);
    }
}

async fn read_fd(fd: &AsyncFd<std::fs::File>, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        let mut guard = fd.readable().await?;
        let result = guard.try_io(|inner| {
            let n = unsafe {
                libc::read(
                    inner.get_ref().as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            if n >= 0 {
                Ok(n as usize)
            } else {
                Err(io::Error::last_os_error())
            }
        });

        match result {
            Ok(Ok(n)) => return Ok(n),
            Ok(Err(e)) => return Err(e),
            Err(_) => continue,
        }
    }
}

async fn write_fd(fd: &AsyncFd<std::fs::File>, data: &[u8]) -> io::Result<usize> {
    loop {
        let mut guard = fd.writable().await?;
        let result = guard.try_io(|inner| {
            let n = unsafe {
                libc::write(
                    inner.get_ref().as_raw_fd(),
                    data.as_ptr().cast(),
                    data.len(),
                )
            };
            if n >= 0 {
                Ok(n as usize)
            } else {
                Err(io::Error::last_os_error())
            }
        });

        match result {
            Ok(Ok(n)) => return Ok(n),
            Ok(Err(e)) => return Err(e),
            Err(_) => continue,
        }
    }
}

enum PtyWrite {
    Data(Vec<u8>),
    Veof,
}

async fn run_pty_session(
    handle: Handle,
    channel: ChannelId,
    shell: &Path,
    spec: &CommandSpec,
    pty: PtyConfig,
    envs: &[(String, String)],
    mut ctl_rx: mpsc::Receiver<SessionCtl>,
) -> io::Result<()> {
    let winsize = nix::pty::Winsize {
        ws_row: pty.rows,
        ws_col: pty.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let openpty = nix::pty::openpty(Some(&winsize), None).map_err(io::Error::from)?;

    let slave = std::fs::File::from(openpty.slave);
    let master = std::fs::File::from(openpty.master);

    // AsyncFd 要求底层 fd 非阻塞：openpty 返回的 master 默认是阻塞 fd，
    // 否则 readable() 返回就绪后 libc::read 仍会阻塞 tokio worker 线程。
    // O_NONBLOCK 属于 open file description，try_clone() dup 出的 fd 共享该标志；
    // slave 是独立的 file description（交给子进程），保持阻塞语义不变。
    set_nonblocking(&master)?;

    let mut cmd = build_command(shell, spec, envs);
    cmd.env("TERM", &pty.term);
    cmd.stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    cmd.kill_on_drop(true);

    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn()?;
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("子进程没有 PID"))?;

    let master_rd = register_async(master.try_clone()?)?;
    let resize_fd = master.try_clone()?;

    let reader = {
        let handle = handle.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            loop {
                match read_fd(&master_rd, &mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        if handle.data(channel, buf[..n].to_vec()).await.is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    // 子进程退出后 slave 关闭，master 读返回 EIO
                    Err(_) => break,
                }
            }
        })
    };

    let (write_tx, mut write_rx) = mpsc::channel::<PtyWrite>(256);
    let writer = {
        let master_wr = register_async(master)?;
        tokio::spawn(async move {
            let mut pending: Vec<u8> = Vec::new();
            let mut offset = 0usize;
            let mut eof_pending = false;

            loop {
                if pending.is_empty() && !eof_pending {
                    match write_rx.recv().await {
                        Some(PtyWrite::Data(data)) => {
                            if data.is_empty() {
                                continue;
                            }
                            pending = data;
                            offset = 0;
                        }
                        Some(PtyWrite::Veof) => eof_pending = true,
                        None => break,
                    }
                }

                if pending.is_empty() {
                    if eof_pending {
                        eof_pending = false;
                        if write_fd(&master_wr, &[0x04]).await.is_err() {
                            break;
                        }
                    }
                    continue;
                }

                match write_fd(&master_wr, &pending[offset..]).await {
                    Ok(0) => break,
                    Ok(n) => {
                        offset += n;
                        if offset >= pending.len() {
                            pending.clear();
                            offset = 0;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        })
    };

    let mut outcome: Option<u32> = None;
    loop {
        tokio::select! {
            ctl = ctl_rx.recv() => {
                match ctl {
                    Some(SessionCtl::Data(data)) => {
                        if write_tx.send(PtyWrite::Data(data)).await.is_err() {
                            break;
                        }
                    }
                    Some(SessionCtl::Eof) => {
                        let _ = write_tx.send(PtyWrite::Veof).await;
                    }
                    Some(SessionCtl::WindowChange { cols, rows }) => {
                        set_winsize(&resize_fd, cols, rows);
                        kill_group(pid, libc::SIGWINCH);
                    }
                    Some(SessionCtl::Signal(sig)) => kill_group(pid, sig),
                    Some(SessionCtl::Close) | None => break,
                }
            }
            status = child.wait() => {
                outcome = Some(exit_code(status));
                break;
            }
        }
    }

    let Some(code) = outcome else {
        kill_group(pid, libc::SIGKILL);
        reader.abort();
        writer.abort();
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Ok(());
    };

    drop(write_tx);
    let mut reader = reader;
    if tokio::time::timeout(Duration::from_millis(500), &mut reader)
        .await
        .is_err()
    {
        reader.abort();
    }
    writer.abort();
    finish(&handle, channel, code).await;
    Ok(())
}

enum StdinMsg {
    Data(Vec<u8>),
    Eof,
}

async fn run_pipe_session(
    handle: Handle,
    channel: ChannelId,
    shell: &Path,
    spec: &CommandSpec,
    envs: &[(String, String)],
    mut ctl_rx: mpsc::Receiver<SessionCtl>,
) -> io::Result<()> {
    let mut cmd = build_command(shell, spec, envs);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.process_group(0);
    cmd.kill_on_drop(true);

    let mut child = cmd.spawn()?;
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("子进程没有 PID"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("无法获取子进程 stdin"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("无法获取子进程 stdout"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("无法获取子进程 stderr"))?;

    let out_task = {
        let handle = handle.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 32768];
            loop {
                match stdout.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        if handle.data(channel, buf[..n].to_vec()).await.is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })
    };

    let err_task = {
        let handle = handle.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 32768];
            loop {
                match stderr.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        if handle
                            .extended_data(channel, 1, buf[..n].to_vec())
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })
    };

    let (stdin_tx, mut stdin_rx) = mpsc::channel::<StdinMsg>(256);
    let stdin_task = tokio::spawn(async move {
        while let Some(msg) = stdin_rx.recv().await {
            match msg {
                StdinMsg::Data(data) => {
                    if stdin.write_all(&data).await.is_err() {
                        break;
                    }
                }
                StdinMsg::Eof => break,
            }
        }
    });
    let mut stdin_tx = Some(stdin_tx);

    let mut outcome: Option<u32> = None;
    loop {
        tokio::select! {
            ctl = ctl_rx.recv() => {
                match ctl {
                    Some(SessionCtl::Data(data)) => {
                        if let Some(tx) = &stdin_tx {
                            let _ = tx.send(StdinMsg::Data(data)).await;
                        }
                    }
                    Some(SessionCtl::Eof) => {
                        if let Some(tx) = stdin_tx.take() {
                            let _ = tx.send(StdinMsg::Eof).await;
                        }
                    }
                    Some(SessionCtl::WindowChange { .. }) => {}
                    Some(SessionCtl::Signal(sig)) => kill_group(pid, sig),
                    Some(SessionCtl::Close) | None => break,
                }
            }
            status = child.wait() => {
                outcome = Some(exit_code(status));
                break;
            }
        }
    }

    let Some(code) = outcome else {
        kill_group(pid, libc::SIGKILL);
        out_task.abort();
        err_task.abort();
        stdin_task.abort();
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Ok(());
    };

    drop(stdin_tx);
    let mut out_task = out_task;
    let mut err_task = err_task;
    let joined = tokio::time::timeout(Duration::from_millis(500), async {
        let _ = (&mut out_task).await;
        let _ = (&mut err_task).await;
    })
    .await;
    if joined.is_err() {
        out_task.abort();
        err_task.abort();
    }
    stdin_task.abort();
    finish(&handle, channel, code).await;
    Ok(())
}
