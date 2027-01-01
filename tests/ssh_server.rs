use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use russh::keys::{Algorithm, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{Channel, ChannelMsg, client};
use tokio::net::TcpListener;
use tsrexec::auth::{AuthMode, key_fingerprint};
use tsrexec::server::{SharedConfig, SshHandler};

struct TestClient;

impl client::Handler for TestClient {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

fn test_shell() -> PathBuf {
    if Path::new("/bin/bash").exists() {
        PathBuf::from("/bin/bash")
    } else {
        PathBuf::from("/bin/sh")
    }
}

async fn start_server(
    auth: AuthMode,
    authorized_keys: HashSet<String>,
    allow_peers: Vec<String>,
) -> SocketAddr {
    let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let methods = match auth {
        AuthMode::Key => russh::MethodSet::from(&[russh::MethodKind::PublicKey][..]),
        AuthMode::Tailnet => russh::MethodSet::from(&[russh::MethodKind::None][..]),
    };
    let config = Arc::new(russh::server::Config {
        keys: vec![host_key],
        methods,
        auth_rejection_time: Duration::from_millis(10),
        auth_rejection_time_initial: Some(Duration::ZERO),
        inactivity_timeout: None,
        ..Default::default()
    });

    let shared = Arc::new(SharedConfig {
        shell: test_shell(),
        auth,
        authorized_keys,
        allow_peers,
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((stream, remote)) = listener.accept().await else {
                break;
            };
            let handler = SshHandler::new_local(shared.clone(), remote);
            let config = config.clone();
            tokio::spawn(async move {
                if let Ok(session) = russh::server::run_stream(config, stream, handler).await {
                    let _ = session.await;
                }
            });
        }
    });

    addr
}

fn client_key() -> PrivateKey {
    PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap()
}

async fn connect(addr: SocketAddr, key: &PrivateKey) -> client::Handle<TestClient> {
    let config = Arc::new(client::Config::default());
    let mut handle = client::connect(config, addr, TestClient).await.unwrap();
    let result = handle
        .authenticate_publickey(
            "tester",
            PrivateKeyWithHashAlg::new(Arc::new(key.clone()), None),
        )
        .await
        .unwrap();
    assert!(result.success(), "publickey 认证应当成功");
    handle
}

fn absorb(
    msg: ChannelMsg,
    stdout: &mut Vec<u8>,
    stderr: &mut Vec<u8>,
    status: &mut Option<u32>,
) -> bool {
    match msg {
        ChannelMsg::Data { data } => stdout.extend_from_slice(&data),
        ChannelMsg::ExtendedData { data, ext } => {
            if ext == 1 {
                stderr.extend_from_slice(&data);
            }
        }
        ChannelMsg::ExitStatus { exit_status } => *status = Some(exit_status),
        ChannelMsg::Close => return true,
        _ => {}
    }
    false
}

async fn wait_contains(
    channel: &mut Channel<client::Msg>,
    stdout: &mut Vec<u8>,
    stderr: &mut Vec<u8>,
    status: &mut Option<u32>,
    needle: &str,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if String::from_utf8_lossy(stdout).contains(needle) {
            return;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "等待输出 {needle:?} 超时，已收到: {:?}",
            String::from_utf8_lossy(stdout)
        );
        let msg = tokio::time::timeout(remaining, channel.wait())
            .await
            .expect("等待输出超时")
            .expect("通道提前关闭");
        if absorb(msg, stdout, stderr, status) {
            panic!(
                "通道提前关闭，已收到: {:?}",
                String::from_utf8_lossy(stdout)
            );
        }
    }
}

async fn wait_exit(
    channel: &mut Channel<client::Msg>,
    stdout: &mut Vec<u8>,
    stderr: &mut Vec<u8>,
    status: &mut Option<u32>,
) -> u32 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(code) = *status {
            return code;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "等待退出状态超时");
        let msg = tokio::time::timeout(remaining, channel.wait())
            .await
            .expect("等待退出状态超时")
            .expect("通道提前关闭");
        if absorb(msg, stdout, stderr, status) {
            break;
        }
    }
    status.expect("未收到退出状态")
}

#[tokio::test(flavor = "multi_thread")]
async fn exec_runs_command_and_returns_streams_and_exit_code() {
    let key = client_key();
    let mut authorized = HashSet::new();
    authorized.insert(key_fingerprint(key.public_key()));
    let addr = start_server(AuthMode::Key, authorized, vec![]).await;

    let handle = connect(addr, &key).await;
    let mut channel = handle.channel_open_session().await.unwrap();
    channel
        .exec(true, "printf 'out'; printf 'err' >&2; exit 7")
        .await
        .unwrap();

    let (mut stdout, mut stderr, mut status) = (Vec::new(), Vec::new(), None);
    let code = wait_exit(&mut channel, &mut stdout, &mut stderr, &mut status).await;
    assert_eq!(stdout, b"out");
    assert_eq!(stderr, b"err");
    assert_eq!(code, 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn exec_receives_stdin_and_eof() {
    let key = client_key();
    let mut authorized = HashSet::new();
    authorized.insert(key_fingerprint(key.public_key()));
    let addr = start_server(AuthMode::Key, authorized, vec![]).await;

    let handle = connect(addr, &key).await;
    let mut channel = handle.channel_open_session().await.unwrap();
    channel.exec(true, "cat").await.unwrap();
    channel.data_bytes(b"hello stdin\n".to_vec()).await.unwrap();
    channel.eof().await.unwrap();

    let (mut stdout, mut stderr, mut status) = (Vec::new(), Vec::new(), None);
    let code = wait_exit(&mut channel, &mut stdout, &mut stderr, &mut status).await;
    assert_eq!(stdout, b"hello stdin\n");
    assert_eq!(code, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn rejects_unknown_public_key() {
    let authorized_key = client_key();
    let mut authorized = HashSet::new();
    authorized.insert(key_fingerprint(authorized_key.public_key()));
    let addr = start_server(AuthMode::Key, authorized, vec![]).await;

    let wrong_key = client_key();
    let config = Arc::new(client::Config::default());
    let mut handle = client::connect(config, addr, TestClient).await.unwrap();
    let result = handle
        .authenticate_publickey(
            "tester",
            PrivateKeyWithHashAlg::new(Arc::new(wrong_key), None),
        )
        .await;

    // Err 表示服务端直接断开连接，同样视为拒绝
    if let Ok(auth) = result {
        assert!(!auth.success());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tailnet_auth_mode_accepts_none() {
    let addr = start_server(AuthMode::Tailnet, HashSet::new(), vec![]).await;
    let config = Arc::new(client::Config::default());
    let mut handle = client::connect(config, addr, TestClient).await.unwrap();
    let result = handle.authenticate_none("tester").await.unwrap();
    assert!(result.success());

    let mut channel = handle.channel_open_session().await.unwrap();
    channel.exec(true, "printf tailnet-ok").await.unwrap();
    let (mut stdout, mut stderr, mut status) = (Vec::new(), Vec::new(), None);
    let code = wait_exit(&mut channel, &mut stdout, &mut stderr, &mut status).await;
    assert_eq!(stdout, b"tailnet-ok");
    assert_eq!(code, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn allow_peers_rejects_unresolvable_local_peer() {
    let addr = start_server(AuthMode::Tailnet, HashSet::new(), vec!["allowed".into()]).await;
    let config = Arc::new(client::Config::default());
    let mut handle = client::connect(config, addr, TestClient).await.unwrap();
    let result = handle.authenticate_none("tester").await;

    // Err 表示服务端直接断开连接，同样视为拒绝
    if let Ok(auth) = result {
        assert!(!auth.success());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pty_shell_supports_io_resize_and_exit_code() {
    // 硬超时兜底：若 PTY master 重新变回阻塞 fd，tokio worker 会被卡死，
    // 下面的 sleep/wait 将永不返回；超时能让回归直接失败而不是挂住整个测试。
    tokio::time::timeout(Duration::from_secs(20), pty_shell_case())
        .await
        .expect("PTY 会话在 20s 内未完成（疑似 runtime 被阻塞）");
}

async fn pty_shell_case() {
    let key = client_key();
    let mut authorized = HashSet::new();
    authorized.insert(key_fingerprint(key.public_key()));
    let addr = start_server(AuthMode::Key, authorized, vec![]).await;

    let handle = connect(addr, &key).await;
    let mut channel = handle.channel_open_session().await.unwrap();
    channel
        .request_pty(true, "xterm", 80, 24, 0, 0, &[])
        .await
        .unwrap();
    channel.request_shell(true).await.unwrap();

    let (mut stdout, mut stderr, mut status) = (Vec::new(), Vec::new(), None);
    tokio::time::sleep(Duration::from_millis(300)).await;

    channel
        .data_bytes("printf 'pty-%s\\n' ok\n".as_bytes().to_vec())
        .await
        .unwrap();
    wait_contains(
        &mut channel,
        &mut stdout,
        &mut stderr,
        &mut status,
        "pty-ok",
    )
    .await;

    channel
        .data_bytes("stty size\n".as_bytes().to_vec())
        .await
        .unwrap();
    wait_contains(&mut channel, &mut stdout, &mut stderr, &mut status, "24 80").await;

    channel.window_change(120, 40, 0, 0).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    channel
        .data_bytes("stty size\n".as_bytes().to_vec())
        .await
        .unwrap();
    wait_contains(
        &mut channel,
        &mut stdout,
        &mut stderr,
        &mut status,
        "40 120",
    )
    .await;

    channel
        .data_bytes("exit 5\n".as_bytes().to_vec())
        .await
        .unwrap();
    let code = wait_exit(&mut channel, &mut stdout, &mut stderr, &mut status).await;
    assert_eq!(code, 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn openssh_client_can_exec_and_get_exit_code() {
    if tokio::process::Command::new("ssh")
        .arg("-V")
        .output()
        .await
        .is_err()
    {
        return;
    }

    let key = client_key();
    let mut authorized = HashSet::new();
    authorized.insert(key_fingerprint(key.public_key()));
    let addr = start_server(AuthMode::Key, authorized, vec![]).await;

    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("id_ed25519");
    key.write_openssh_file(&key_path, russh::keys::ssh_key::LineEnding::LF)
        .unwrap();

    let output = tokio::process::Command::new("ssh")
        .arg("-F")
        .arg("/dev/null")
        .args(["-o", "StrictHostKeyChecking=no"])
        .args(["-o", "UserKnownHostsFile=/dev/null"])
        .args(["-o", "IdentitiesOnly=yes"])
        .args(["-o", "BatchMode=yes"])
        .args(["-o", "LogLevel=ERROR"])
        .arg("-i")
        .arg(&key_path)
        .arg("-p")
        .arg(addr.port().to_string())
        .arg(format!("tester@{}", addr.ip()))
        .arg("printf 'openssh-ok'; exit 4")
        .output()
        .await
        .unwrap();

    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "openssh-ok",
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(4));
}
