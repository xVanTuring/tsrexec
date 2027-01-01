use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use russh::MethodKind;
use russh::keys::{Algorithm, PrivateKey};
use tailscale::{AuthState, Config, Device};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use tsrexec::auth::{AuthMode, KeySource, load_authorized_keys};
use tsrexec::server::{SharedConfig, SshHandler, TcpForwardMode};

/// 在 tailnet 上运行 SSH 兼容的远程命令/交互式 shell 服务。
///
/// 使用 tailscale-rs 用户态网络栈，不需要 root、TUN 设备或内核模块，
/// 可以直接运行在无特权的 rootless 容器中。
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// 状态目录：存放 Tailscale 节点密钥与 SSH 主机密钥
    #[arg(long, env = "TSREXEC_STATE_DIR", default_value = "./data")]
    state_dir: PathBuf,

    /// Tailscale auth key（首次加入 tailnet 时使用；节点已授权时可省略）
    #[arg(long, env = "TS_AUTH_KEY")]
    auth_key: Option<String>,

    /// 在 tailnet 中注册的主机名
    #[arg(long, env = "TS_HOSTNAME", default_value = "tsrexec")]
    hostname: String,

    /// 自定义 Tailscale control server URL（例如自建 Headscale）
    #[arg(long, env = "TS_CONTROL_URL")]
    control_url: Option<url::Url>,

    /// SSH 监听端口（绑定在 tailnet IP 上）
    #[arg(long, env = "TSREXEC_PORT", default_value_t = 22)]
    port: u16,

    /// 认证模式：key = SSH 公钥认证；tailnet = 仅依赖 tailnet ACL / --allow-peer
    #[arg(long, value_enum, env = "TSREXEC_AUTH", default_value_t = AuthMode::Key)]
    auth: AuthMode,

    /// authorized_keys 文件路径（auth=key 时使用，默认 ~/.ssh/authorized_keys）
    #[arg(long, env = "TSREXEC_AUTHORIZED_KEYS")]
    authorized_keys: Option<PathBuf>,

    /// 只允许匹配的 tailnet 节点连接（可重复/逗号分隔；匹配 hostname、FQDN、IP 或 tag:xxx，支持 * 通配）
    #[arg(
        long = "allow-peer",
        value_name = "PATTERN",
        env = "TSREXEC_ALLOW_PEERS",
        value_delimiter = ','
    )]
    allow_peers: Vec<String>,

    /// 交互式 shell 使用的 shell 路径（默认 $SHELL、/bin/bash 或 /bin/sh）
    #[arg(long, env = "TSREXEC_SHELL")]
    shell: Option<PathBuf>,

    /// TCP 本地端口转发策略（ssh -L / ssh -D）：all = 全部允许；loopback = 仅允许本机回环；none = 禁用
    #[arg(
        long,
        value_enum,
        env = "TSREXEC_TCP_FORWARD",
        default_value_t = TcpForwardMode::All
    )]
    tcp_forward: TcpForwardMode,

    /// 为节点申请的 tailnet tag（可重复，例如 tag:server）
    #[arg(long = "tag", value_name = "TAG")]
    tags: Vec<String>,

    /// 将节点注册为 ephemeral（离线一段时间后自动从 tailnet 删除）
    #[arg(long)]
    ephemeral: bool,
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    run(cli).await
}

async fn run(cli: Cli) -> Result<()> {
    let Cli {
        state_dir,
        auth_key,
        hostname,
        control_url,
        port,
        auth,
        authorized_keys,
        allow_peers,
        shell,
        tcp_forward,
        tags,
        ephemeral,
    } = cli;

    tokio::fs::create_dir_all(&state_dir)
        .await
        .with_context(|| format!("创建状态目录失败: {}", state_dir.display()))?;
    tokio::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700))
        .await
        .with_context(|| format!("设置状态目录权限失败: {}", state_dir.display()))?;

    let host_key = load_or_create_host_key(&state_dir).await?;

    let authorized_keys = match auth {
        AuthMode::Key => {
            let path = authorized_keys.unwrap_or_else(default_authorized_keys_path);
            // 启动时校验一次（坏文件尽早失败）；运行期每次认证重读，增删公钥即时生效
            let keys = load_authorized_keys(&path)?;
            info!(path = %path.display(), count = keys.len(), "已加载 authorized_keys（热加载）");
            KeySource::File(path)
        }
        AuthMode::Tailnet => {
            warn!(
                allow_peers = ?allow_peers,
                "认证模式为 tailnet：能通过 tailnet ACL/--allow-peer 访问的客户端无需 SSH 公钥即可登录"
            );
            KeySource::Inline(HashSet::new())
        }
    };

    let shell = shell.unwrap_or_else(default_shell);
    if !shell.exists() {
        bail!("shell 不存在: {}", shell.display());
    }

    let ts_key_path = state_dir.join("tailscale_keys.json");
    let mut config = Config::default_with_key_file(&ts_key_path)
        .await
        .with_context(|| format!("加载 Tailscale 节点密钥失败: {}", ts_key_path.display()))?;
    config.requested_hostname = Some(hostname.clone());
    config.requested_tags = tags;
    config.ephemeral = ephemeral;
    if let Some(url) = control_url {
        config.control_server_url = url;
    }

    let dev = Device::new(&config, auth_key)
        .await
        .context("启动 Tailscale 设备失败")?;

    wait_for_authorization(&dev).await?;

    let ipv4 = dev
        .ipv4_addr()
        .await
        .context("获取 tailnet IPv4 地址失败")?;
    let listen_addr = std::net::SocketAddr::from((ipv4, port));

    let methods = match auth {
        AuthMode::Key => russh::MethodSet::from(&[MethodKind::PublicKey][..]),
        AuthMode::Tailnet => russh::MethodSet::from(&[MethodKind::None][..]),
    };
    let ssh_config = Arc::new(russh::server::Config {
        keys: vec![host_key],
        methods,
        auth_rejection_time: Duration::from_secs(1),
        auth_rejection_time_initial: Some(Duration::ZERO),
        inactivity_timeout: None,
        keepalive_interval: Some(Duration::from_secs(30)),
        nodelay: true,
        ..Default::default()
    });

    let shared = Arc::new(SharedConfig {
        shell: shell.clone(),
        auth,
        authorized_keys,
        allow_peers,
        tcp_forward,
    });

    let listener = dev
        .tcp_listen(listen_addr)
        .await
        .with_context(|| format!("监听 tailnet 地址失败: {listen_addr}"))?;

    info!(%listen_addr, hostname = %hostname, shell = %shell.display(), ?tcp_forward, "tailnet SSH 服务已启动");
    info!("客户端连接示例: ssh -p {port} {ipv4}");

    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    loop {
        tokio::select! {
            _ = sigint.recv() => {
                info!("收到 SIGINT，正在退出");
                break;
            }
            _ = sigterm.recv() => {
                info!("收到 SIGTERM，正在退出");
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok(conn) => {
                        let remote = conn.remote_addr();
                        let handler = SshHandler::new(shared.clone(), dev.clone(), remote);
                        let config = ssh_config.clone();
                        tokio::spawn(async move {
                            match russh::server::run_stream(config, conn, handler).await {
                                Ok(session) => {
                                    if let Err(e) = session.await {
                                        tracing::debug!(?remote, error = %e, "SSH 会话错误");
                                    }
                                }
                                Err(e) => {
                                    warn!(?remote, error = %e, "建立 SSH 连接失败");
                                }
                            }
                        });
                    }
                    Err(e) => {
                        warn!(error = %e, "接受 tailnet 连接失败");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }
    }

    dev.force_shutdown(Some(Duration::from_secs(3))).await;
    Ok(())
}

async fn wait_for_authorization(dev: &Device) -> Result<()> {
    loop {
        match dev
            .is_authorized()
            .await
            .context("查询 Tailscale 授权状态失败")?
        {
            AuthState::Authorized => return Ok(()),
            AuthState::NotAuthorized(url) => {
                warn!(%url, "节点尚未授权：请在浏览器打开上面的链接完成登录（等待中…）");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
}

async fn load_or_create_host_key(state_dir: &Path) -> Result<PrivateKey> {
    let path = state_dir.join("ssh_host_ed25519_key");
    if path.exists() {
        let key = PrivateKey::read_openssh_file(&path)
            .with_context(|| format!("读取 SSH 主机密钥失败: {}", path.display()))?;
        return Ok(key);
    }

    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .context("生成 SSH 主机密钥失败")?;
    key.write_openssh_file(&path, russh::keys::ssh_key::LineEnding::LF)
        .with_context(|| format!("写入 SSH 主机密钥失败: {}", path.display()))?;
    info!(path = %path.display(), "已生成新的 SSH 主机密钥");
    Ok(key)
}

fn default_authorized_keys_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
        .join(".ssh/authorized_keys")
}

fn default_shell() -> PathBuf {
    if let Some(shell) = std::env::var_os("SHELL") {
        let path = PathBuf::from(shell);
        if path.is_absolute() && path.exists() {
            return path;
        }
    }
    for candidate in ["/bin/bash", "/bin/sh"] {
        let path = PathBuf::from(candidate);
        if path.exists() {
            return path;
        }
    }
    PathBuf::from("/bin/sh")
}
