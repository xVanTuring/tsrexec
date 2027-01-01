## 一键安装

```bash
curl -fsSL https://raw.githubusercontent.com/xVanTuring/tsrexec/main/install.sh | bash
```

脚本会自动探测架构、优先选静态产物、校验 sha256，装到 `~/.local/bin`；没有对应产物时回退到 `cargo install`。想先看看内容再执行：

```bash
curl -fsSL -o install.sh https://raw.githubusercontent.com/xVanTuring/tsrexec/main/install.sh && less install.sh && bash install.sh
```

## 产物说明

| 文件 | 说明 |
| :--- | :--- |
| `*-x86_64-unknown-linux-musl.tar.gz` | 静态链接（**推荐**）：与 libc 无关，glibc / musl 发行版通用 |
| `*-aarch64-unknown-linux-musl.tar.gz` | ARM64 静态链接（树莓派 / NAS / ARM 服务器） |
| `*-x86_64-unknown-linux-gnu.tar.gz` | glibc 动态链接（需要目标机 glibc ≥ 2.39） |

每个包内含 `tsrexec` 与 `VERSION`。`SHA256SUMS.txt` 覆盖本次全部产物。

## 快速开始

```bash
install -d -m 700 ./data
tsrexec --state-dir ./data --hostname my-box --authorized-keys ~/.ssh/authorized_keys
```

首次运行若节点未授权，日志会打印一个 `https://login.tailscale.com/a/...` 链接，浏览器打开完成登录即可（或传 `--auth-key`）。启动后日志给出 tailnet IP 与 `ssh -p 22 <ip>` 示例。

## 请注意

- tailscale-rs（纯用户态 Tailscale 实现）仍是实验性项目，未经安全审计，本版本未做生产环境验证。
- NAT 网络（Docker bridge / rootless pasta）下入站 SSH 经 DERP 中继**实测可用**；host 网络可直连、延迟更低。服务重启后有 30 秒～5 分钟的入站恢复窗口（对端旧 WireGuard 会话过期后自动恢复），首次连接不受影响。详见 README 的“已知限制”。

完整文档见仓库 README.md。
