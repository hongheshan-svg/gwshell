# GWShell 登录服务器（可选）

这是一个很小的独立服务，让**同一个人的多台电脑**在“用微信登录”之后互相找到对方，用于 GWShell 的“我的设备”。

它**不是**信任的来源：

- 服务器和微信都不能决定一台电脑能不能加入设备组。登录只表示“这台电脑自称和你是同一个人”，并给出一份“可以去试试”的电脑列表（endpoint id + 名称）。
- 真正让一台电脑加入的是：设备组里**已有的那台电脑上的人点“同意”**，并且两边屏幕上显示**同一个 6 位核对码**。核对码由双方的 endpoint id（iroh 证明）和双方各自的随机数算出，随机数先提交承诺、后公开，所以中间人无法凑出一致的码。
- 恶意或被攻破的服务器最多能让登录失败（拒绝服务），不能让陌生电脑入组。已经配对的设备也不会因为退出登录、服务器消失或删除账号而被移除。

不配置服务器地址时，GWShell 里完全看不到这个功能。

## 它保存什么

SQLite 文件 `login.db`（在 `GWSHELL_DATA_DIR` 里）只有：

| 内容         | 说明                                                                                        |
| ------------ | ------------------------------------------------------------------------------------------- |
| 账号标识     | 微信 unionid（没有则 openid）经**带密钥的 HMAC-SHA256** 得到的哈希。不存昵称、头像、原始 id |
| 令牌         | 只存 SHA-256 哈希，有过期时间，可吊销                                                       |
| 设备         | endpoint id（公钥）、设备名、最后注册时间                                                   |
| 进行中的登录 | state、轮询密钥、确认密钥的哈希，5 分钟后清除                                               |

微信返回的 access_token 用完即丢，不落盘。日志里没有任何密钥、code、state、令牌。

`hash.key`（在数据目录里，权限 600）是 HMAC 的密钥。**丢了它，所有账号会变成“新账号”**（用户重新登录并重新加入即可，设备组本身不受影响）。**泄露它，别人可以对已知的 unionid 做离线比对**，所以请保护好。也可以用 `GWSHELL_HASH_KEY` / `GWSHELL_HASH_KEY_FILE` 提供。

## 1. 注册微信开放平台

1. 打开 <https://open.weixin.qq.com>，用企业或个人主体注册开发者账号并完成认证（网站应用需要认证，微信会收费并审核，周期以微信为准）。
2. 在“管理中心 → 网站应用”创建应用，申请**微信登录**能力，等待审核通过。
3. 审核通过后拿到 **AppID** 和 **AppSecret**。
4. 在应用设置里填写**授权回调域**：只填域名（不带 `https://`、不带路径），例如 `login.example.com`。它必须等于下面 `GWSHELL_PUBLIC_URL` 的域名。
5. 准备一个域名，并让它解析到你的服务器，并配好 HTTPS 证书（见下）。

AppSecret 只放在服务器上，不要写进代码、仓库或 GWShell 客户端。

## 2. 配置

只通过环境变量。密钥类变量可以改用 `变量名_FILE` 指向一个只有服务账号能读的文件（权限必须是 600，否则拒绝启动）。

| 变量                                              | 必填 | 含义                                                                                                                         |
| ------------------------------------------------- | ---- | ---------------------------------------------------------------------------------------------------------------------------- |
| `GWSHELL_PUBLIC_URL`                              | 是   | 对外地址，`https://login.example.com`（仅回环地址允许 http）                                                                 |
| `GWSHELL_WECHAT_APPID`                            | 是   | 微信 AppID                                                                                                                   |
| `GWSHELL_WECHAT_SECRET` / `_FILE`                 | 是   | 微信 AppSecret                                                                                                               |
| `GWSHELL_HASH_KEY` / `_FILE`                      | 否   | 64 位十六进制；不设则首次启动在数据目录生成 `hash.key`                                                                       |
| `GWSHELL_DATA_DIR`                                | 否   | 数据目录，默认 `./data`                                                                                                      |
| `GWSHELL_LISTEN`                                  | 否   | 监听地址，默认 `127.0.0.1:8787`                                                                                              |
| `GWSHELL_TRUST_PROXY`                             | 否   | 设为 `1` 时按 `X-Forwarded-For` 的最后一项限速（仅在可信反向代理之后使用）。**有反向代理时必须设**，否则所有用户共用一个额度 |
| `GWSHELL_RATE_PER_MINUTE`                         | 否   | 每个地址每分钟的请求额度，默认 300。等待扫码的一台电脑每分钟约用 40，同一网络里的电脑共用一个额度                            |
| `GWSHELL_LOGIN_TTL_SECS`                          | 否   | 一次登录的有效期，默认 300                                                                                                   |
| `GWSHELL_TOKEN_TTL_SECS`                          | 否   | 令牌有效期，默认 30 天                                                                                                       |
| `GWSHELL_WECHAT_AUTHORIZE` / `GWSHELL_WECHAT_API` | 否   | 仅用于测试（指向模拟微信）。默认就是微信官方地址                                                                             |

## 3. 运行（必须放在 HTTPS 后面）

```sh
cd server
cargo build --release
GWSHELL_PUBLIC_URL=https://login.example.com \
GWSHELL_WECHAT_APPID=… \
GWSHELL_WECHAT_SECRET_FILE=/etc/gwshell/secret \
GWSHELL_DATA_DIR=/var/lib/gwshell-login \
GWSHELL_TRUST_PROXY=1 \
./target/release/gwshell-login-server
```

服务本身只讲 HTTP，监听在回环地址；用 Caddy / nginx 等反向代理提供 HTTPS 并转发到它。例如 Caddy：

```
login.example.com {
    reverse_proxy 127.0.0.1:8787
}
```

建议用 systemd 以专用的低权限用户运行，数据目录只给该用户读写。

服务已经设置：请求体上限 16 KiB、15 秒超时、按地址限速、严格的安全响应头（CSP `default-src 'none'`、HSTS、`nosniff`、`DENY` 等）、所有页面文字做 HTML 转义。

## 4. 在 GWShell 里启用

“设置 → 远程主机 → 远程连接服务器 → 登录服务器”填 `https://login.example.com`（仅回环地址可用 http）。保存后，“我的设备”下面出现“用微信登录”。

流程：在每台电脑上点“用微信登录”→ 浏览器里扫码 → **确认页会显示是哪台电脑（名称和 ID 前缀），点“是”才算登录**（防止别人把自己的电脑绑到你的账号上）→ 已入组的电脑上弹出带核对码的询问 → 两边核对一致后同意。

## 5. 删除数据

- 单个用户：GWShell 里“删除服务器上的账号”，会删除该账号的全部设备、令牌和进行中的登录。
- 整个服务：停服务，删除数据目录（`login.db`、`hash.key`）。

## 6. 测试

```sh
cd server
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

测试用本机回环上的**模拟微信**，不会连接微信或任何真实服务器。客户端与真实服务器的完整流程测试在 `src-tauri`：

```sh
cd src-tauri && GWSHELL_E2E=1 cargo test --lib the_whole_flow
```

它会构建并启动本目录的服务（回环地址），不设 `GWSHELL_E2E=1` 时跳过。
