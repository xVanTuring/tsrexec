use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use russh::keys::{Algorithm, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{Channel, ChannelMsg, client};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tsrexec::auth::{AuthMode, KeySource, key_fingerprint};
use tsrexec::server::{SharedConfig, SshHandler, TcpForwardMode};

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
    start_server_with_forward(auth, authorized_keys, allow_peers, TcpForwardMode::All).await
}

async fn start_server_with_forward(
    auth: AuthMode,
    authorized_keys: HashSet<String>,
    allow_peers: Vec<String>,
    tcp_forward: TcpForwardMode,
) -> SocketAddr {
    start_server_with_source(
        auth,
        KeySource::Inline(authorized_keys),
        allow_peers,
        tcp_forward,
    )
    .await
}

async fn start_server_with_source(
    auth: AuthMode,
    authorized_keys: KeySource,
    allow_peers: Vec<String>,
    tcp_forward: TcpForwardMode,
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
        tcp_forward,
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

/// 尝试公钥认证，返回是否成功（连接/认证失败均视为 false）。
async fn try_auth(addr: SocketAddr, key: &PrivateKey) -> bool {
    let config = Arc::new(client::Config::default());
    let Ok(mut handle) = client::connect(config, addr, TestClient).await else {
        return false;
    };
    match handle
        .authenticate_publickey(
            "tester",
            PrivateKeyWithHashAlg::new(Arc::new(key.clone()), None),
        )
        .await
    {
        Ok(auth) => auth.success(),
        Err(_) => false,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn authorized_keys_file_hot_reload() {
    let key_a = client_key();
    let key_b = client_key();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("authorized_keys");
    let line_a = format!("{}\n", key_a.public_key().to_openssh().unwrap());
    let line_b = format!("{}\n", key_b.public_key().to_openssh().unwrap());
    std::fs::write(&path, &line_a).unwrap();

    let addr = start_server_with_source(
        AuthMode::Key,
        KeySource::File(path.clone()),
        vec![],
        TcpForwardMode::All,
    )
    .await;

    // 初始只有 key_a：key_b 被拒
    assert!(!try_auth(addr, &key_b).await);

    // 追加 key_b → 不重启服务，下一次连接即生效
    std::fs::write(&path, format!("{line_a}{line_b}")).unwrap();
    assert!(try_auth(addr, &key_b).await, "追加公钥后应立即认证通过");

    // 移除 key_b → 立即失效
    std::fs::write(&path, &line_a).unwrap();
    assert!(!try_auth(addr, &key_b).await, "移除公钥后应立即认证失败");

    // key_a 全程可用
    assert!(try_auth(addr, &key_a).await);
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

async fn start_echo_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut reader, mut writer) = stream.into_split();
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
                let _ = writer.shutdown().await;
            });
        }
    });
    addr
}

#[tokio::test(flavor = "multi_thread")]
async fn direct_tcpip_forwards_traffic_bidirectionally() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let echo_addr = start_echo_server().await;
        let key = client_key();
        let mut authorized = HashSet::new();
        authorized.insert(key_fingerprint(key.public_key()));
        let addr = start_server(AuthMode::Key, authorized, vec![]).await;

        let handle = connect(addr, &key).await;
        let channel = handle
            .channel_open_direct_tcpip("127.0.0.1", u32::from(echo_addr.port()), "127.0.0.1", 54321)
            .await
            .unwrap();

        let mut stream = channel.into_stream();
        let payload: Vec<u8> = (0..65_536u32).map(|i| (i % 251) as u8).collect();
        let write_payload = payload.clone();
        let (mut reader, mut writer) = tokio::io::split(&mut stream);
        let write_fut = async move {
            writer.write_all(&write_payload).await.unwrap();
            writer.shutdown().await.unwrap();
        };
        let read_fut = async move {
            let mut buf = Vec::with_capacity(65_536);
            reader.read_to_end(&mut buf).await.unwrap();
            buf
        };
        let (_, echoed) = tokio::join!(write_fut, read_fut);
        assert_eq!(echoed, payload);
    })
    .await
    .expect("direct-tcpip 双向转发超时");
}

#[tokio::test(flavor = "multi_thread")]
async fn direct_tcpip_enforces_tcp_forward_policy() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let echo_addr = start_echo_server().await;
        let key = client_key();
        let mut authorized = HashSet::new();
        authorized.insert(key_fingerprint(key.public_key()));

        // TcpForwardMode::None 拒绝全部转发（含 loopback）
        let none_addr = start_server_with_forward(
            AuthMode::Key,
            authorized.clone(),
            vec![],
            TcpForwardMode::None,
        )
        .await;
        let none_handle = connect(none_addr, &key).await;
        let res = none_handle
            .channel_open_direct_tcpip("127.0.0.1", u32::from(echo_addr.port()), "127.0.0.1", 11111)
            .await;
        assert!(res.is_err(), "tcp-forward=none 应当拒绝端口转发");

        // TcpForwardMode::Loopback 允许 127.0.0.1，拒绝非回环目标
        let lb_addr =
            start_server_with_forward(AuthMode::Key, authorized, vec![], TcpForwardMode::Loopback)
                .await;
        let lb_handle = connect(lb_addr, &key).await;

        let denied = lb_handle
            .channel_open_direct_tcpip("192.0.2.1", 80, "127.0.0.1", 11112)
            .await;
        assert!(denied.is_err(), "tcp-forward=loopback 应当拒绝非回环地址");

        let channel = lb_handle
            .channel_open_direct_tcpip("127.0.0.1", u32::from(echo_addr.port()), "127.0.0.1", 11113)
            .await
            .unwrap();
        let mut stream = channel.into_stream();
        stream.write_all(b"loopback-ok").await.unwrap();
        stream.shutdown().await.unwrap();
        let mut echoed = Vec::new();
        stream.read_to_end(&mut echoed).await.unwrap();
        assert_eq!(echoed, b"loopback-ok");
    })
    .await
    .expect("direct-tcpip 策略测试超时");
}

#[tokio::test(flavor = "multi_thread")]
async fn direct_tcpip_rejects_unreachable_target_without_blocking_session() {
    tokio::time::timeout(Duration::from_secs(10), async {
        // 分配一个临时端口后立即关闭，使其拒绝连接
        let unused_port = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };

        let key = client_key();
        let mut authorized = HashSet::new();
        authorized.insert(key_fingerprint(key.public_key()));
        let addr = start_server(AuthMode::Key, authorized, vec![]).await;

        let handle = connect(addr, &key).await;
        let res = handle
            .channel_open_direct_tcpip("127.0.0.1", u32::from(unused_port), "127.0.0.1", 22222)
            .await;
        assert!(res.is_err(), "不可达目标应当拒绝 channel open");

        // 同一条 SSH 连接上的后续 exec 会话必须仍可用
        let mut channel = handle.channel_open_session().await.unwrap();
        channel.exec(true, "printf still-alive").await.unwrap();
        let (mut stdout, mut stderr, mut status) = (Vec::new(), Vec::new(), None);
        let code = wait_exit(&mut channel, &mut stdout, &mut stderr, &mut status).await;
        assert_eq!(stdout, b"still-alive");
        assert_eq!(code, 0);
    })
    .await
    .expect("不可达端口转发测试超时");
}

#[tokio::test(flavor = "multi_thread")]
async fn openssh_client_local_port_forward_works() {
    if tokio::process::Command::new("ssh")
        .arg("-V")
        .output()
        .await
        .is_err()
    {
        return;
    }

    tokio::time::timeout(Duration::from_secs(15), async {
        let echo_addr = start_echo_server().await;
        let key = client_key();
        let mut authorized = HashSet::new();
        authorized.insert(key_fingerprint(key.public_key()));
        let addr =
            start_server_with_forward(AuthMode::Key, authorized, vec![], TcpForwardMode::Loopback)
                .await;

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("id_ed25519");
        key.write_openssh_file(&key_path, russh::keys::ssh_key::LineEnding::LF)
            .unwrap();

        let fwd_port = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };

        let mut child = tokio::process::Command::new("ssh")
            .arg("-N")
            .arg("-F")
            .arg("/dev/null")
            .args(["-o", "StrictHostKeyChecking=no"])
            .args(["-o", "UserKnownHostsFile=/dev/null"])
            .args(["-o", "IdentitiesOnly=yes"])
            .args(["-o", "BatchMode=yes"])
            .args(["-o", "ExitOnForwardFailure=yes"])
            .args(["-o", "LogLevel=ERROR"])
            .arg("-i")
            .arg(&key_path)
            .arg("-p")
            .arg(addr.port().to_string())
            .arg("-L")
            .arg(format!(
                "127.0.0.1:{fwd_port}:127.0.0.1:{}",
                echo_addr.port()
            ))
            .arg(format!("tester@{}", addr.ip()))
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let mut tcp = loop {
            match TcpStream::connect(("127.0.0.1", fwd_port)).await {
                Ok(stream) => break stream,
                Err(_) => {
                    if let Some(status) = child.try_wait().unwrap() {
                        panic!("ssh -L 提前退出: {status}");
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        };

        tcp.write_all(b"hello-via-ssh-L\n").await.unwrap();
        tcp.shutdown().await.unwrap();
        let mut echoed = Vec::new();
        tcp.read_to_end(&mut echoed).await.unwrap();
        assert_eq!(echoed, b"hello-via-ssh-L\n");

        let _ = child.kill().await;
        let _ = child.wait().await;
    })
    .await
    .expect("OpenSSH ssh -L 端到端转发测试超时");
}
