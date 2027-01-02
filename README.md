# tsrexec

在 **tailnet 上直接提供 SSH 兼容的远程命令执行、交互式 shell 与 TCP 端口转发（`ssh -L` / `ssh -D`）**，运行于**完全无特权**的环境（rootless 容器、无 root、无 TUN、无内核模块）。

与 `tailscale serve --ssh` 或 `tailscaled --tun=userspace-networking` + `sshd` 的方案不同，tsrexec 不依赖宿主机的 `tailscaled`，也不需要任何网络管理权限：它用 [tailscale-rs](https://crates.io/crates/tailscale) 的纯用户态网络栈自己加入 tailnet，再把这个栈上的 TCP 流直接交给 [russh](https://crates.io/crates/russh) SSH 服务端。

> ⚠️ tailscale-rs 目前是实验性实现（官方声明未经安全审计，NAT 穿透大量依赖 DERP 中继）。请把它当作开发/内网工具，不要用于生产敏感场景或暴露到公网。

---

## 目录结构

```
src/main.rs     CLI、状态目录、SSH 主机密钥、Tailscale Device 启动与授权等待、accept 循环、优雅退出
src/server.rs   russh Handler：认证、peer 身份解析与 --allow-peer 过滤、channel 生命周期
src/session.rs  子进程会话：管道模式（exec）与 PTY 模式（shell），窗口调整、信号转发、进程组清理
src/auth.rs     认证模式与 authorized_keys 解析
src/peer.rs     tailnet 对端信息与通配符匹配
tests/          基于 russh 客户端 + 系统 OpenSSH 客户端的集成测试
install.sh      一键安装脚本（探测架构、下载静态产物、校验 sha256）
```

## 工作原理

```
tailnet 对端 ──TCP(stream)──► tailscale-rs 用户态栈 ──dev.tcp_listen(tailnet_ip:port)──► russh 服务端
                                                                        │
                                                     SshHandler（认证 / peer 过滤）
                                                                        │
                                                    tokio::spawn(run_session(..))
                                                                        │
                                          PTY: openpty + setsid + TIOCSCTTY ──► shell 子进程
                                          管道: stdin/stdout/stderr ─────────► shell -c '命令'
```

几个关键设计：

1. **不使用 `Device::serve_ssh`**。`tailscale::ssh::TailnetServer::new_client(dev, addr)` 无法注入运行时配置（authorized_keys、shell、allow_peers 等），所以 `main.rs` 直接用 `dev.tcp_listen(tailnet_ip:port)` + `russh::server::run_stream` 自建 accept 循环——效果与 `serve_ssh` 相同，但配置完全可控。
2. **peer 身份**。连接来源 IP 通过 `dev.peer_by_tailnet_ip(ip)` 查询；查不到时回退 `dev.peers_with_route(ip)`，以支持经 subnet router 进入的连接。
3. **进程身份**。SSH 用户名只用于日志；子进程始终以服务自身的 uid 运行，不做用户切换（符合容器场景的预期）。
4. **数据持久化**。`--state-dir` 保存节点密钥 `tailscale_keys.json` 与 SSH 主机密钥 `ssh_host_ed25519_key`（首次启动自动生成），权限 `0700`。
5. **PTY 细节**。`openpty` 返回的 master 默认是**阻塞** fd；必须显式设置 `O_NONBLOCK` 再交给 `AsyncFd`，否则 `read()` 会卡死 tokio worker 线程并拖停整个 runtime 定时器。stderr 在管道模式下走 SSH extended data（`ext = 1`）。

## 构建

需要 Rust ≥ 1.92（edition 2024）。`aws-lc-sys`（russh 的密码学后端）需要 C 工具链、cmake、perl。

```bash
cargo build --release
```

默认产物为动态链接二进制，glibc 版本要求取决于构建环境（可用 `objdump -T target/release/tsrexec | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -1` 自查）。

### musl 静态构建（推荐分发方式）

静态产物与 libc 无关，同一个二进制在 glibc / musl 发行版上都能跑（已实测：x86_64 musl 产物在 Alpine 容器内通过全部集成测试）。以 Fedora（`dnf install musl-gcc musl-libc-static`）/ Debian（`apt install musl-tools`）为例：

```bash
rustup target add x86_64-unknown-linux-musl
export CC_x86_64_unknown_linux_musl=musl-gcc
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc
cargo build --release --locked --target x86_64-unknown-linux-musl
# 验证：ldd 应报告 statically linked
```

## 运行

```bash
# 1) 准备状态目录与公钥
install -d -m 700 ./data

# 2) 启动（auth key 可省略：省略时会打印交互式授权 URL，浏览器打开即可登录）
tsrexec --state-dir ./data \
  --hostname tsrexec \
  --authorized-keys ~/.ssh/authorized_keys \
  --allow-peer 'node-a*,tag:dev'
```

启动日志会给出可用的连接方式：

```
INFO tailnet SSH 服务已启动  listen_addr=100.x.y.z:22 hostname=tsrexec shell=/bin/bash
INFO 客户端连接示例: ssh -p 22 100.x.y.z
```

客户端侧（tailnet 内任意节点）：

```bash
ssh -p 22 100.x.y.z                 # 交互式 shell（自动请求 PTY）
ssh -p 22 100.x.y.z 'uname -a'      # 远程命令，stdout/stderr/exit code 均透传
ssh -t -p 22 100.x.y.z tmux new -A -s main   # 显式申请 PTY
ssh -N -L 18080:127.0.0.1:8080 -p 22 100.x.y.z  # 本地端口转发（访问远端容器内 8080 服务）
ssh -N -D 1080 -p 22 100.x.y.z      # 动态 SOCKS5 代理（基于 direct-tcpip）
```

如果节点名已纳入 MagicDNS，也可以 `ssh tsrexec`。

### 命令行参数

| 参数 | 环境变量 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `--state-dir` | `TSREXEC_STATE_DIR` | `./data` | 节点密钥与主机密钥目录（自动 `0700`） |
| `--auth-key` | `TS_AUTH_KEY` | — | 首次加入 tailnet 的 auth key；已授权节点可省略 |
| `--hostname` | `TS_HOSTNAME` | `tsrexec` | 在 tailnet 中注册的主机名 |
| `--control-url` | `TS_CONTROL_URL` | 官方 | 自建 control server（如 Headscale） |
| `--port` | `TSREXEC_PORT` | `22` | 绑定在 tailnet IP 上的端口；用户态栈绑定低端口**无需特权** |
| `--auth` | `TSREXEC_AUTH` | `key` | `key` 或 `tailnet`，见下 |
| `--authorized-keys` | `TSREXEC_AUTHORIZED_KEYS` | `$HOME/.ssh/authorized_keys` | `auth=key` 时的公钥来源（**热加载**：每次认证重读，增删即时生效） |
| `--allow-peer` | `TSREXEC_ALLOW_PEERS` | 空（全部允许） | 可重复或逗号分隔 |
| `--shell` | `TSREXEC_SHELL` | `$SHELL` → `/bin/bash` → `/bin/sh` | 交互式 shell 路径 |
| `--tcp-forward` | `TSREXEC_TCP_FORWARD` | `all` | 本地 TCP 端口转发策略（`ssh -L` / `ssh -D`）：`all`（全部允许）、`loopback`（仅回环地址）、`none`（禁用） |
| `--tag` | — | — | 为节点申请的 tailnet tag，可重复 |
| `--ephemeral` | — | `false` | 注册为临时节点，离线一段时间后自动移除 |

日志级别用 `RUST_LOG` 控制（`EnvFilter` 语法）。tailscale-rs 自身日志比较吵，建议：

```bash
RUST_LOG='info,ts_=warn,rumqttc=warn' tsrexec --state-dir ./data
```

## 认证模型

访问控制有两层，**建议同时启用**。

### 第一层：谁能连到 tailnet（网络层）

Tailscale ACL 决定谁能访问这台节点的 22 端口。这一层由你的 tailnet 策略负责，tsrexec 不重复实现。

### 第二层：谁能登录 SSH（应用层）

- **`--auth key`（默认）**：标准 SSH 公钥认证。公钥来自 `--authorized-keys`（默认 `$HOME/.ssh/authorized_keys`），支持注释行与 `options` 前缀，按 SHA256 指纹匹配。**热加载**：文件在每次认证时重读，追加/删除公钥下一次连接即生效，无需重启服务；文件读取失败时拒绝该次认证（不影响服务进程）。
- **`--auth tailnet`**：接受 `none` 认证方法，即**不要求 SSH 公钥**，完全依赖 tailnet ACL 与 `--allow-peer`。这与官方 Tailscale SSH 的授权模型一致——方便，但请把 ACL 收紧，并确认你的 tailnet 账号本身是可信边界。

### `--allow-peer` 白名单

无论哪种认证模式，都可以再叠加对端主机名白名单：

- 匹配对象：peer 的 **hostname**、**FQDN**、**tailnet IP**，或 `tag:xxx`（对端节点的 tailnet tag）。
- 通配符：`*` 与 `?`，大小写不敏感。例：`node-a*`、`*.ts.net`、`tag:dev`、`100.64.0.*`。
- **为空时允许所有 tailnet 对端**（仍需通过认证）；**一旦配置，无法解析身份的来源一律拒绝**（例如经不受支持的途径进入、查不到 peer 的连接）。

```bash
tsrexec --allow-peer 'node-a*' --allow-peer 'tag:dev'
tsrexec --allow-peer 'node-a1,node-a2,my-nas.tailnet-name.ts.net'   # 等价写法：逗号分隔
```

## 在容器内安装与长期运行

典型部署：把 tsrexec 二进制**手动安装进一个已有的长期容器**（distrobox、podman/docker 容器均可），作为常驻服务运行。不需要容器镜像、不需要特权、不需要 TUN。

### 网络环境

容器网络模式影响连接质量，但**不是硬门槛**：

- **host 网络**（distrobox 默认；独立容器 `--network=host`）：可直连，延迟最低，推荐。
- **NAT 网络**（Docker 默认 bridge、rootless pasta 等）：入站 SSH **经 DERP 中继可用**——已在 rootless pasta 下实测 exec / stdin / PTY / 退出码全部通过，180s 长连接跨过 WireGuard rekey 不断线。延迟取决于中继节点；UDP 打洞成功时会自动升级为直连。
- **服务重启后的恢复窗口**：tsrexec 重启后，曾连接过的对端设备仍持旧 WireGuard 会话发包，上游实现只丢弃、不主动触发重新握手，入站需等对端会话过期后重新握手（实测 30 秒～5 分钟不等）。**首次连接不受影响**；重启后客户端重试即可。

判断方法：容器内 `ip addr` 能看到宿主机接口（含 `tailscale0`）即 host 网络；只有一个 `eth0` 且地址是 `10.0.2.x`（pasta）/ `172.17.x.x`（Docker bridge）等则是 NAT 网络。

### 安装

容器内有 curl + bash 即可一键安装（静态 musl 产物与 libc 无关，glibc/musl 容器通用）：

```bash
# 仅安装二进制（默认 ~/.local/bin）
curl -fsSL https://raw.githubusercontent.com/xVanTuring/tsrexec/main/install.sh | bash

# 安装 + 交互式填写节点名、公钥与守护配置（多台机器推荐，避免撞名）
curl -fsSL https://raw.githubusercontent.com/xVanTuring/tsrexec/main/install.sh | bash -s -- --setup

# 非交互一行部署（显式指定节点名、状态目录、supervisor 托管；国内网络可加 --mirror）
curl -fsSL https://raw.githubusercontent.com/xVanTuring/tsrexec/main/install.sh | bash -s -- \
  --setup \
  --hostname gpu-4090-01 \
  --state-dir /data/tsrexec \
  --supervisor
```

`install.sh` 支持的常用参数：`--setup`（生成 `run.sh` / `auth.env` / 可选 `supervisor` 配置）、`--hostname NAME`（校验合法 DNS 节点名，未传时在 `--setup` 下从 `/dev/tty` 交互提示填写）、`--state-dir DIR`、`--auth-key KEY`（以 `0600` 写入 `auth.env`）、`--pubkey "ssh-..."`、`--allow-peer PATTERN`、`--tag TAG`、`--mirror URL`、`--version vX.Y.Z`、`--prefix DIR`、`--from-source`。

也可以手动下载 release 的 `tsrexec-<版本>-<target>.tar.gz`（对照 `SHA256SUMS.txt` 校验），或 `cargo install --git https://github.com/xVanTuring/tsrexec.git --locked tsrexec`。

### 长期运行

```bash
# 状态目录放在容器的持久卷上（节点密钥 + SSH 主机密钥都在这里）
install -d -m 700 /data/tsrexec

TS_AUTH_KEY=tskey-xxx tsrexec \
  --state-dir /data/tsrexec \
  --hostname my-box \
  --authorized-keys /data/tsrexec/authorized_keys \
  --allow-peer 'node-a*'
```

- **不要加 `--ephemeral`**：长期实例应注册为持久节点。首次启动用 auth key 或浏览器打开日志里的授权 URL 完成授权；之后状态目录里的节点密钥让进程**重启免重新授权、tailnet IP 不变**。
- **状态目录必须持久**：容器重建后只要挂回同一目录，节点身份与主机密钥都不变（客户端不会报 host key 变更）。
- **进程守护**：交给容器里已有的机制（entrypoint、supervisor、systemd 等）。首次启动建议在前台跑（或 tmux/screen 里），完成授权、确认日志正常后再纳入守护；崩溃重启由守护机制负责，状态目录保证重启免授权。
- **无特权运行已实测**：`--cap-drop=ALL`、`--security-opt no-new-privileges`、`--read-only`（配可写 `/tmp` 与状态目录）、非 root（`--user 1000:1000`）下全部集成测试通过。PTY 不需要特权（`/dev/pts/ptmx` 是 `crw-rw-rw-`）。
- **SELinux**：宿主机卷挂进容器要带 `:Z`（私有）/`:z`（共享），否则写状态目录 `Permission denied`。
- 非 root 运行时注意 `HOME` 指向（默认 authorized_keys 路径依赖 `$HOME`），建议显式传 `--authorized-keys`；交互式 shell 需要容器里有 `/bin/bash`（或 `--shell /bin/sh`）。

## 测试

```bash
cargo test
```

覆盖内容（4 项单元测试 + 12 项集成测试，全部通过）：

| 测试 | 验证点 |
| :--- | :--- |
| `wildcard_matching` / `peer_matches_patterns` | 通配符与 hostname/FQDN/IP/tag 匹配 |
| `parses_plain_comment_and_option_lines` | authorized_keys 解析（注释、options 前缀、坏行忽略） |
| `tcp_forward_mode_checks_loopback_hosts` | `--tcp-forward` 回环地址策略判定 |
| `exec_runs_command_and_returns_streams_and_exit_code` | stdout / stderr（extended data）/ exit code |
| `exec_receives_stdin_and_eof` | stdin 写入 + EOF，`cat` 回显 |
| `pty_shell_supports_io_resize_and_exit_code` | PTY 读写、`stty size` 初值、`window_change` 后为 `40 120`、`exit 5` |
| `rejects_unknown_public_key` | 未授权公钥被拒 |
| `authorized_keys_file_hot_reload` | 公钥文件追加/删除后**不重启**即时生效 |
| `tailnet_auth_mode_accepts_none` | `none` 认证 + exec |
| `allow_peers_rejects_unresolvable_local_peer` | 配置 `--allow-peer` 后无法解析身份的来源被拒 |
| `openssh_client_can_exec_and_get_exit_code` | **系统 OpenSSH 客户端真实握手**并取回 exit code |
| `direct_tcpip_forwards_traffic_bidirectionally` | `direct-tcpip` 双向流式转发（64 KiB 完整回显） |
| `direct_tcpip_enforces_tcp_forward_policy` | `--tcp-forward none` 与 `loopback` 策略隔离 |
| `direct_tcpip_rejects_unreachable_target_without_blocking_session` | 不可达端口拒绝且不阻塞同会话后续 exec |
| `openssh_client_local_port_forward_works` | **系统 OpenSSH 客户端 `ssh -N -L` 端到端端口转发** |

已在 rootless Podman 内验证：

```bash
# 全 7 项集成测试在 --cap-drop=ALL --security-opt no-new-privileges --read-only 下通过
# 同时验证了容器 root 与 --user 1000:1000 两种身份（PTY 在两者下均可用）
podman run --rm --cap-drop=ALL --security-opt no-new-privileges --read-only \
  --tmpfs /tmp:size=64m,mode=1777 \
  -v ./target/release/build/tsrexec/<hash>/out/ssh_server-<hash>:/t/ssh_server:ro,Z \
  ghcr.io/ublue-os/fedora-toolbox:latest /t/ssh_server --test-threads=1
```

在同一套无特权约束下，服务本体也能正常启动：生成主机密钥 → 用纯用户态栈连上 control server → 打印交互式授权 URL 等待登录。

### 真实 tailnet 端到端（已验证）

在真实 tailnet 上以 `--network=host` 的 rootless 容器验证过：

- `tailscale ping` 直连（非 DERP 中继）；
- exec：stdout/stderr 分离、exit code 透传；stdin + EOF 回显；
- 交互式 PTY：`tty`/`stty size` 正常、窗口调整、PTY 内 `exit N` 的退出码透传；
- 对端身份解析（真实 netmap 路径）与 `--allow-peer` 拒绝、未授权公钥拒绝；
- 持久状态目录：进程杀掉重启后免重新授权、tailnet IP 不变；
- **NAT 网络（rootless pasta）下经 DERP 纯中继**：上述会话功能全部通过，180s 长连接跨过 WireGuard rekey 不断线；
- 运行层兼容性：glibc（Fedora / Ubuntu 24.04，含无 bash 仅 dash 的场景）与 musl（Alpine + OpenSSH 客户端）均通过。

## 已知限制

- **不支持 sftp / scp**：`subsystem_request` 一律返回 failure。传文件请走 `ssh host 'cat > f' < f` 之类的管道，或直接用 tailnet 上的其他服务。
- **不做用户切换**：所有会话都是服务进程的 uid，SSH 用户名只出现在日志里；`--auth tailnet` 下这点尤其需要留意。
- **仅 IPv4 监听**：绑定 `dev.ipv4_addr()`，IPv6 tailnet 地址暂未支持。
- **PTY 与管道模式互斥**：请求了 PTY 时，子进程的 stderr 会合并进 stdout（PTY 语义如此），不会走 extended data。
- **服务重启后的入站恢复窗口**：重启后对端设备仍持旧 WireGuard 会话发包，tailscale-rs（ts_tunnel 0.8.1）对未知会话只告警丢弃（`session not found`）、不主动触发重新握手，需等对端会话过期后重新握手才恢复（实测 30 秒～5 分钟）。首次连接不受影响；长期运行的实例很少重启，影响有限。
- **经 DERP 中继的 disco ping 被忽略**：ts_runtime 0.8.1 对非 UDP 来源的 ping 不回 pong（`disco.rs` 的 `sender.as_udp()` 检查），因此无法借中继 ping 建立直连路径；但**不影响 DERP 中继承载数据**——纯中继下入站 SSH 已实测可用（见「测试」一节）。
- **中继延迟**：NAT 网络下打洞不成功时流量经 DERP 中继，交互延迟明显高于直连；对延迟敏感时优先 host 网络。

## 安全注意事项

- 主机密钥首次启动时生成并落盘于 `--state-dir`，请像对待 `ssh_host_*_key` 一样保护该目录（`0700`，勿纳入镜像层或 Git）。
- `--auth tailnet` 等于「tailnet 即凭证」：任何能通过 ACL 连到端口、且匹配 `--allow-peer` 的对端都能拿到一个 shell。**必须**同时配置 `--allow-peer` 或收紧 ACL。
- auth key 通过环境变量传入，注意 `docker inspect` / `podman inspect` 与 shell 历史都会留存；更稳妥的做法是从文件读取或使用 systemd `LoadCredential`。
- 会话结束或连接断开时按**进程组** `SIGKILL` 清理子进程；若你在容器里看到残留 shell，按 pid 精确清理（`kill -9 -<pgid>`），避免宽泛的 `pkill -f`。
