# Changelog

All notable changes to this project are documented in this file.

## [Unreleased]

### Fixed

- 修复 Codex 登录令牌到期后，Windows 挂件可以查额度、WSL 内 OMP 却无法续期的问题。仅在需要取令牌时为 Codex 子进程传递本机 HTTP 代理端口；WSL NAT 使用宿主机网关，镜像网络使用回环，已有 WSL 代理优先。未启用代理的软路由环境保持原有行为。
- 修复 Windows 桌面自启时 Codex 额度一直超时的问题：额度和重置卡查询自动使用当前用户启用的手动系统代理（如 Clash Verge），保留显式代理环境变量和绕过规则；未开代理时仍由系统路由直连，适用于家用软路由。其他平台的网络设置不变。
- Codex 卡片本机用量补计官方桌面版和 CLI 的本地会话，与原有 OMP、Pi 用量合并。优先读取逐次响应的 `token_usage_record`，相同响应的分支、归档副本与额度快照不再重复计入；不改变官方额度、积分或凭据。

## 0.4.0 - 2026-12-04

### Added

- 现有平台卡片合并显示 Pi 本机会话的 Token 用量。只读扫描 `~/.pi/agent/sessions/**/*.jsonl`，按逐次调用的真实提供商、模型和时间归类，采用 `totalTokens`（缺失时加总输入、输出、缓存读写）；用条目 ID 和毫秒时间去重 Pi 分支及 OMP 迁移副本，优先保留 OMP 的原始归属。仅影响本机用量，不读取 Pi 凭据，不改变额度查询或卡片显示开关。自定义会话目录可用 `CODING_QUOTA_PI_SESSIONS`。
- 智谱 Coding Plan（`glm`）卡片新增对 Claude Code / CCU 接入模式的联动支持：不额外重复挂出 Claude 卡片，而是把 `~/.claude/projects/**/*.jsonl` 中以 `glm-` 开头的助手会话（含 `glm-5.4` / `glm-5.4[1m]`，按 `message.id` 去重）合并计入智谱卡片本机 Token 用量统计（1天/7天/30天/累计）；同时当 omp 未保存 `zhipu-coding-plan` 凭据时，自动兜底只读 `~/.claude-profiles/<槽位>/{api,gateway}.env`（优先当前 `.current` 激活槽位）或 `~/.claude/settings.json` 中指向智谱域名的 `ANTHROPIC_AUTH_TOKEN` / `ANTHROPIC_API_KEY`。
- 支持直接只读复用 WSL / 本机正版 Claude Code（`~/.claude/.credentials.json`、`~/.claude.json` 及 `~/.claude-profiles/<槽位>/` 多账号存档）的 OAuth 凭据与本地会话用量（`~/.claude/projects/**/*.jsonl`）：当配置了多个 Claude 账号槽位时，自动在同一张 Claude 卡片内并列展示全部账号的 5 小时与每周剩余额度，并以 `★` 标出当前 `claude-use` 激活的槽位（如 `1·ht9989 · 5 小时窗口`、`★2·haitao.tony · 5 小时窗口`）；每次请求前先经无凭据的 `api.anthropic.com/cdn-cgi/trace`（兜底 `claude.ai/cdn-cgi/trace`）严格校验出口同时满足 `loc=US` 且 `ip=192.220.35.115`，非专属美国家宽出口立即本地熔断不发 Token，请求头对齐正版 `claude-cli/2.1.310 (external, cli)` UA。
- MiniMax 卡片在本机 MiniMax Code 登录态仍有效时，额外显示积分余额和周重置卡库存。额度窗口仍来自订阅 Key 的 `token_plan/remains`；积分与用量弹窗一致，读 `POST /matrix/api/v1/commerce/get_membership_info` 的 `op_credit_summary.total_remaining_amount`（该字段缺失时才用 `opcredit_balance`，确认为 0 也显示），不使用 `token_plan_credit.remaining_credits`。重置卡只读 `reset_card/list` 的数量和最早到期日。登录过期或接口失败时不编造 0，也不改写 MiniMax Code 的登录文件。
- 新增 MiniMax 国内编程套餐卡片：自动读取 omp 中有效的 `minimax-code-cn` 套餐 API key，只读查询官方 `GET https://api.minimaxi.com/v1/token_plan/remains`。显示 5 小时和每周剩余额度、重置倒计时，接入 GUI、TUI、托盘显示开关、拖拽排序、快照、JSON 与本机用量统计；可用 `--provider minimax` / `minimax-code-cn` 单独查询。以官方剩余百分比为准，计数字段为零时不伪造套餐容量；0% 剩余正常显示，未启用或缺少额度的窗口不伪造可用额度。读取实时 SQLite WAL，支持刚新增的凭据与软删除登出。
- 托盘菜单新增「刷新频率」选项（1 / 3 / 5 / 10 / 30 分钟，默认 5 分钟），选择立即生效，持久化在 `%APPDATA%\coding-quota\refresh_interval_secs.txt`。
- 新增 DeepSeek API 账户余额卡片：读取 omp 中有效的 `deepseek` API key，只读调用官方 `GET https://api.deepseek.com/user/balance`。GUI 以白字余额行展示，TUI 同步显示余额；人民币与美元分别保留，不绘制虚假的额度百分比或进度条。支持托盘显示开关、`--provider deepseek`、快照、JSON 与现有本机用量统计。余额为零照常显示；响应金额缺失或无效时按查询失败处理，GUI/TUI 保留 24 小时内的旧余额并标明数据年龄，登出后隐藏且不从缓存复活。原有 Codex 积分余额与重置卡显示保持不变。
- GUI 厂商卡片支持拖拽排序：按住卡片拖动时，目标卡片整圈亮起蓝色边框标示落点，松开后完成移动；靠近卡片区上下边缘时自动滚动，可调整屏幕外的卡片。完整厂商顺序持久化到 `%APPDATA%\coding-quota\card_order.txt`，刷新与重启后保留，隐藏/登出的平台重新出现时仍按保存的位置显示。标题栏拖动仍只移动窗口，TUI/快照/JSON 的平台顺序不变。

### Changed

- Antigravity 额度与本机 Token 用量全部切回 Windows 桌面版 Antigravity App（移除 `agy` CLI 与 WSL `sqlite3` 子进程调用）：额度只读复用官方桌面 Hub 本地 RPC（`~/.gemini/antigravity/daemon/hub_*.json`），桌面客户端打开时零子进程毫秒级读取额度与登录邮箱；客户端窗口关闭时按需无窗口启动 `%LOCALAPPDATA%\Programs\antigravity\resources\bin\language_server.exe`（显式关闭 sidecars 与 LSP），客户端重新打开、隐藏卡片或进程退出时自动释放自有后台且绝不结束用户客户端。
- Google Antigravity 卡片本机 Token 用量改为纯 Rust 进程内只读扫描桌面 App 的 `%USERPROFILE%\.gemini\antigravity\conversations\*.db`（仅限本机用户目录，不触碰 `\\wsl.localhost`）：按逐次模型生成统计 input + cache-read + output，保留真实模型分组（Gemini / Claude&GPT）与调用/步骤时间，合并原有 OMP 历史，跟踪已提交 WAL 并跳过创建不足 3 秒的新库。
- 本机 OMP token 用量的「1天」档改为按北京时间每日 00:00:00 清零（不再按滚动过去 24 小时统计）；「7天」「30天」与「累计」统计范围不变。
- TUI 不再向 Windows Terminal 的 `settings.json` 或 `Fragments` 注入 `Coding Quota TUI` 配置文件，并在启动时自动清理早期版本遗留的同名配置项，避免在 PowerShell / Windows Terminal 配置文件列表中残留该条目。
- 挂件加了单实例锁：重复启动 `coding-quota-gui.exe`（双击、开机自启 + 手动启动）不再出现第二个托盘图标和第二路后台刷新，只会弹一句「已经在运行」的提示后退出。锁按登录会话隔离，远程桌面会话里各开一个仍然允许。
- `--watch` 每轮重新读取凭据库：登录、登出、token 轮换、换 `CODING_QUOTA_DB` 都不必重启进程；watch 期间凭据库临时读不到只跳过本轮并打印一行原因，不再让整个 watch 退出（单发 `--snapshot` 仍按原语义直接失败）。
- 新增 Google Antigravity 额度卡片：显示 Gemini 与平台内 Claude/GPT 共享额度的 5 小时、周窗口、剩余百分比及重置时间，共享 bucket 去重。这是 Antigravity 内的模型额度，不是独立 Claude/Codex 订阅额度。GUI、TUI、托盘开关、`--snapshot` / `--json` 和 `--provider antigravity` / `google-antigravity` 均已接入；当前取数来源为官方桌面 Hub 客户端本地接口（见上）。
- 额度告警与 Windows 原生通知：剩余百分比跌破 10%、归零、或重置回满（<10% 回到 ≥50%）时从托盘弹系统气泡，一轮多条合并为一条；只在真实跨越时触发，重启用缓存播种不回放历史。托盘菜单新增「额度告警」开关（默认开启，状态存 `%APPDATA%\coding-quota\alerts_enabled.txt`）与「测试通知」入口。
- 重置卡显示到期时间：智谱重置卡库存接口的每条记录带 `expireTime`，Codex 新增只读查询 `wham/rate-limit-reset-credits` 明细端点拿每张卡的 `expires_at`（数量仍以 usage 端点为准，明细失败只是无日期）。「重置卡：剩余 X 次」行追加可用卡中最早一张的到期日（北京时间 MM-DD，如「重置卡：剩余 5 次 · 最早 10-18 到期」）；GUI、TUI、快照与 `--json`（`resets_expire` 字段）一致。不可用卡、已兑换卡与解析失败的日期不参与计算，`expires_at: null`（永不过期）的卡也不参与。绝不调用消耗重置卡的 consume 接口。

### Fixed
- 修复桌面挂件周期性刷新时闪出黑色控制台窗口：此前调用 `agy.exe` CLI 查额度时，其内置后台自动更新器每 15 分钟以 `DETACHED_PROCESS` 拉起脱离无窗口控制台的子孙进程并触发控制台窗口闪现；切回桌面版 Antigravity 本地 Hub RPC 与进程内 SQLite 用量统计后彻底消除 CLI 子进程。同时 Windows 下改为从注册表 `HKCU\...\Lxss` 读取实际已安装的 WSL 发行版并在 `\\wsl.localhost` 命中后停止重复探测 `\\wsl$`，保留 WSL Claude Code 凭据读取的同时消除对未安装发行版的 WebDAV 回退探测。
- 修复 Claude 多账号槽位模式下非激活槽位令牌过期导致整张卡片进入指数退避并回退为灰态旧数据（严格遵守防封规则）：常规轮询仅对当前激活槽位（`★`）发起网络请求，不在同一连接/同一秒并发轮询多个 Claude 账号，也绝不从第三方二进制代刷 `.credentials.json`；非激活槽位直接只读复用 `last_good.json` 缓存额度（重置时刻已过的窗口自动归零回满），不因备用槽位令牌过期污染激活槽位的实时额度或触发指数退避；同时 `cache.backfill` 不再拿旧缓存覆盖本轮已算出的实时本地 Token 用量。
- 修复 MiniMax 积分和重置卡因本机 MiniMax Code 访问令牌过期或被服务端提前吊销（401 / `status_code=1004`）而消失：只读取最新 `generation` 的凭据记录（不回退旧代记录），当本地已过期或接口返回未授权时按官方 `oauth2/token` 协议自动续期并重试一次，原子写回 `auth.json` / `auth-state.json` 并保留轮换后的 refresh token；续期失败时不删除凭据、不伪造额度。
- 精简 HTTP 报错与旧数据回填提示：401/403/408/5xx 统一收敛为简短中文短语（如 `HTTP 401 登录令牌已过期`、`HTTP 5xx 服务端暂不可用`），不再拼接服务端返回的原始 JSON 撑宽挂件窗口；有缓存额度回填时简化为单行柔和暖色提示（如 `16小时前数据 · 登录令牌已过期`），并对本地已知过期的 Claude Code 令牌跳过网络请求与指数退避，WSL 刷新令牌后下一轮即恢复。

- 消除每轮刷新与用量扫描无条件拉起 `wsl.exe` 子进程导致的杀毒软件拦截：Windows 用户名与 WSL 用户名不同时，直接通过文件系统枚举 `\\wsl.localhost\<distro>\home\*`（及 `\\wsl$`）定位 `.omp/agent/agent.db` 并缓存路径，仅在纯文件探测全部未命中时才兜底调用一次 `wsl.exe`；部署二进制改由 WSL `cp` 直接替换，避免被终端安全软件标记为 `powershell.exe` 释放的可疑程序。
- 修复同平台存在多个 omp OAuth 账号时，token 过期 401 刷新短暂切到另一账号额度（如 Google Antigravity 卡片偶发刷出满额度后又恢复）：SQLite 读取按 `rowid ASC` 稳定排序并为每条启用中的 OAuth 凭据记录 1-based `--account` 序号；调用 `omp token <provider>` 取 token 或 `--force-refresh` 刷新时显式绑定 `--account <N>`，只刷新并返回当前卡片对应账号的 token，不再触发 omp 跨账号额度排序或轮换。
- 修复 Antigravity 共享 5 小时额度在被官方标记 `disabled` 后整行消失：仍有有效额度数据的窗口保留真实剩余值（包括 0%）和恢复时间，不因暂不可用而隐藏；周额度照常显示，缺失或无效的额度仍不伪造。GUI、TUI 与 JSON 使用同一解析结果。
- 放宽过短的连接建立时限：从 5 秒改为 15 秒，整个请求仍受 20 秒总时限约束。连接建立时限覆盖 DNS、TCP、TLS，不是每个 IP 的独立 TCP 超时，也不保证换址或自动重试。同名同路径的 DeepSeek 对照中，5 秒版本两次超时、15 秒版本两次成功；后续全量检查仍观察到少量间歇超时，因此不归因于特定 VPN、不承诺首次失败会自动暖通隧道。未改动代理、DNS、凭据或 TLS 校验。
- 修复 Cursor 卡片始终显示「无凭据」：凭据映射表中的 Cursor 分支曾被相邻平台的新增改动整行覆盖，导致 omp 中已登录的 Cursor 账号无法进入凭据集合，与是否重新登录无关。恢复该分支，并新增覆盖全部平台的映射回归测试，任何平台的映射被漏写或误删都会立即测试失败。
- 修复任务管理器中 exe 图标与「编程额度」子窗口图标不一致：窗口首帧初始化后使用 exe 内嵌资源 1 的系统大、小图标，替换 eframe 默认的「e」图标。通过消息队列延后应用，避免框架首帧设置覆盖；复用现有 `icon.ico`，无需新增图片或依赖。
- 修复 MCP 等次数额度的剩余文案被进度条挤压：预留宽度按实际文字宽度加间距计算，普通百分比保持原有布局；较长的「剩余 3851/4000」完整显示。卡片恢复原有行距、边距和间隔，内容超出屏幕时正常滚动。
- 浮动滚动条保持细窄：常态宽度为 2，悬停与拖动时最大宽度由 10 缩减为 4（egui 逻辑像素），沿用浅灰控件底色以适配透明背景；不改变卡片行距、边距、排序或滚动布局。新增真实 egui 渲染交互回归，覆盖滑块宽度、拖动滚动及不误触卡片换序。
- Kimi 的「总额度」实际就是每周额度：卡片改为直接读官方 `usages.limit_5h` / `usages.limit_7d` 字段（used_ratio），标签修正为「5 小时限额」「每周额度」；`usages` 子对象缺失时逐条退回旧的 `limits[]` / `usage` 块。月额度不在 coding API 返回中（只在 kimi.com 会员页，需浏览器登录态），无法经 omp 凭据显示。
- 把 exe 移动或改名之后，开机自启不再静默失效：启动时检查 `HKCU\...\Run` 里的路径（仅在自启已开启时），与实际位置不一致就改写为当前可执行文件，比较忽略大小写。
- 进程被强杀（关掉终端窗口、结束任务）时来不及删除的只读凭据数据库副本（`%TEMP%\coding-quota-*-agent.db` 及其 `-wal` / `-shm`）现在会在启动时清扫；修改时间不足 10 分钟的副本视为并发进程正在使用，不会误删。
- Devin 的日/周额度现在都是实时值：卡片优先走 omp 同款的 seat-management 接口（`server.codeium.com/exa.seat_management_pb.SeatManagementService/GetUserStatus`，用 omp 里的 `devin` 登录授权），不再出现「非更紧窗口停在旧值、与网页对不上」的情况；无该凭据或请求失败时仍回退 CLI 横幅 + `user_status` 缓存。
- 智谱重置卡不再遗漏：用现有 Coding Plan API key 只读查询 `/api/biz/customer-package-reset/list?targetType=PERSONAL`，按官网的 `available: true` 分别统计 5 小时和周重置卡；GUI、TUI、文本快照和 JSON 均显示对应窗口的剩余次数。不可用记录不计数，查询失败保留正常额度，不伪造零次；不调用消耗重置卡的接口。
- Codex（含 Pro 套餐）现在显示 `/wham/usage` 的 `credits.balance` 积分余额，与限流重置次数分开；重置卡与积分余额均改在主限流窗口（7 天窗口 / 5 小时窗口）进度条下方显示「重置卡：剩余 X 次」与「积分：剩余 X」，文案、位置与样式与智谱保持完全一致，不再堆在卡片顶部。GUI/TUI 的尺寸测量包含新增行，`--snapshot` / `--json` 同步输出。
- 新增 token 用量统计（借鉴 dushan-quota 的数据源思路，纯 Rust 实现）：增量扫描本机 OMP 会话日志（按 mtime+size 缓存，未变文件不重扫），按平台聚合近 1 天 / 7 天 / 30 天 / 本机累计与模型明细，`--json` 输出完整模型树；卡片底部以半透明微黑底条精简展示为紧凑单行「用量：1天 X · 7天 Y · 累计 Z」（过滤信息重叠的近 30 天，去掉多余的 `.0` 尾随），高亮白字适配浅色明亮桌面壁纸；智谱卡片独立第二行展示「官方：30天 W」；Google Antigravity 卡片自动按模型前缀将用量精确拆分为「Gemini：...」与「Claude&GPT：...」双行独立显示，分别对应上方的 Gemini 额度与 Claude&GPT 共享额度。
- MCP 每月额度现在显示剩余次数：智谱接口里 MCP 行的 `number=1` 是套餐标志位不是总量，之前 75/4000 被当成 1% 的百分比条。修正为按 `currentValue`（已用）+ `remaining`（剩余）计算总量，GUI、TUI、快照与 JSON 一致显示 `剩余 3925/4000` 这样的次数。
- 卡片增多或屏幕较小时，GUI 正文现在可纵向滚动，TUI 支持方向键、PgUp/PgDn、Home/End，末张 Antigravity 卡片不再因高度上限不可达。TUI 的量高、滚动范围与实际自动换行使用同一口径；长错误提示换行后也能滚到最后一项。

## 0.3.1 - 2026-09-26

### Added

- Claude provider card for Claude Pro / Max subscriptions, read from the omp `anthropic` OAuth login: 5-hour and weekly windows (plus per-model weekly windows when the plan has them) from the same `/api/oauth/usage` endpoint Claude Code's `/usage` uses, with the plan name (Pro / Max 5x / Max 20x) from `/api/oauth/profile`, looked up at most every 6 hours per account because the endpoint's rate limit is shared with omp and Claude Code. Falls back to the newer `limits` array when the legacy `five_hour` / `seven_day` fields are absent. Console API-key logins have no subscription quota and are treated as unsubscribed.

### Fixed

- Refresh rounds no longer fail en masse with `请求超时`: the blocking Devin banner fetch (up to 25s) ran inside `tokio::join!` and stalled every other provider's request until they all hit the 20s timeout. It now runs on the blocking thread pool.
- The Devin plan name no longer picks up TUI noise from the headless console (model selector `SWE-2 Max`, `Press alt+m to switch between available models`, `clipboard` glued to `Pro`); the plan is matched as a known plan-name suffix.
- Devin's weekly line no longer sometimes repeats the daily value: the CLI banner shows only whichever quota is tighter (the daily one once it runs lower than the weekly), but it was always taken as the weekly quota. The live banner value is now attributed to the daily or weekly window by its reset time, and the other window comes from the `user_status` cache.
- HTTP 429 responses are reported as one short line (`HTTP 429 请求过于频繁，稍后自动重试`) instead of the raw JSON body, which stretched the widget to its maximum width.
- A transient credential-store read failure no longer turns Devin's card into an error line: Devin reads the CLI banner rather than the credential database, so its last good quota stays on screen while the other cards report the failure.
- Cached quotas older than 24 hours are no longer shown as a fallback: the card keeps only the error instead of a multi-day-old value (Kimi had been displaying 09-20 numbers for five days).

### Changed

- The widget now draws each provider as soon as its data arrives instead of waiting for the slowest one: Codex / Cursor land in a second or two, while the Devin CLI banner (up to 25s) fills in its card afterwards. The refresh icon keeps spinning until the whole round is done, including rounds where every provider is skipped.
- A provider that keeps failing is retried with exponential backoff (5 minutes, doubling to a 1-hour cap, reset by the first success) instead of being re-requested every round. While it is deferred the card keeps the last known quota and adds a line saying when it will retry, which matters for Claude because its usage endpoint shares a rate limit with Claude Code and omp.
- The HTTP client is created once and reused across rounds, so connections and TLS sessions stay alive instead of being re-established each refresh.

## 0.3.0 - 2026-09-19

### Added

- Devin provider card: the weekly quota is fetched live from the CLI banner via a hidden `conhost.exe` launch of `devin.exe` (safe alongside running Devin tasks), and the daily quota is merged in from the CLI's `user_status` cache. Helper processes are spawned without console windows, so the widget no longer flashes a black console every refresh round.
- Providers hidden in the tray menu are now skipped entirely — no requests and no token refresh, treating hidden as unsubscribed. The CLI and TUI still fetch all providers.

### Fixed

- The last-good cache now merges successful reports per provider instead of rewriting the whole file per round, so a partially failed round no longer discards good data for the other providers.
- The tray icon is now removed when the widget exits: the add/delete calls used different icon ids, and the normal exit path never reached the tray thread's cleanup. The icon is now deleted synchronously from `on_exit`.
- Devin's daily quota line no longer disappears while a quota is exhausted: the `user_status` protobuf omits zero-valued fields (proto3), which used to make the whole cache read fail. Missing fields are now treated as 0% remaining.

### Changed

- Renamed the executables: `coding-quota-tui.exe` (terminal TUI/CLI, was `coding-quota.exe`) and `coding-quota-gui.exe` (desktop widget, was `coding-quota-desktop.exe`).
- TUI reloads omp credentials on every refresh and hides providers whose credentials were removed, including after logout. Hidden providers no longer reserve vertical space; transient credential-read failures retain the startup credentials rather than falsely treating all accounts as logged out.
- Credential loading now excludes rows with a non-null `disabled_cause`. omp logout marks credentials `deleted by user` instead of deleting their rows; both UIs now treat these accounts as unauthorized rather than querying stale tokens.
- The CLI now reports its version with `--version` and lists all six providers (including Devin) in `--help`.

## 0.2.0 - 2026-09-10

### Added

- Codex remaining rate-limit reset count (`rate_limit_reset_credits.available_count`), shown in the desktop widget, TUI and `--snapshot` output.
- Desktop widget width is fitted to the widest report card instead of being fixed at 340px, so longer titles are no longer clipped on the right. 340 stays as the lower bound, so the widget keeps its usual width and only grows when the content needs more.
- Failed refreshes now keep showing the last good quota values with the error message alongside, instead of replacing the card with an error-only line. Last good reports are cached in `%APPDATA%\coding-quota\last_good.json` (so data survives a restart, e.g. network not ready at boot); restored values are drawn dimmed and labelled with their age. Applies to the desktop widget and the TUI; `--json`/`--snapshot` still report the raw result of the current round.
- Transport errors are condensed to a short phrase (`连接失败` / `请求超时`) instead of the full reqwest message with its URL, so error lines fit the widget card in one line.
- Clicking refresh (title-bar button or tray menu) spins the refresh icon itself until the new snapshot arrives; existing cards stay visible. The same spin covers the first load.
- TUI title-bar refresh spinner (braille) while a round is in flight; existing cards stay visible. First load included. Refresh no longer blocks the event loop.
- TUI layout: status dot per provider, reset time (`N天后重置`) at the right edge of the label row, remaining percent in a uniform-width bold column, and highlighted [Q]/[R] keys. Bars stretch to fill the card width with a dimmed track so only the filled part carries the status color, and the window height fits the content instead of a fixed 34 rows.
- Kimi's 5h limit window is now listed above the total quota (applies to the desktop widget, TUI and snapshot output).
- `--demo` renders the TUI with mock data (identities are `demo@example.com` etc.) for previews and screenshots, without touching credentials or the network.

## 0.1.0 - 2026-08-28

### Added

- Unified coding-plan quota viewer TUI (`coding-quota`) for Codex, Grok, GLM, Kimi, and Cursor; localized and compact layout.
- Desktop tray app (`coding-quota-desktop`): tray icon with runtime-drawn rounded progress ring, launch with Windows, per-provider visibility menu, quit from tray while the window is hidden.
- Window position memory and auto-fitted window height; providers without credentials are hidden.
- Borderless draggable TUI frame with locked dimensions and aligned reset times.
- Windows Terminal launchers: frameless TUI profile (hidden scrollbar, hidden profile entry) and desktop app shortcut.
- Cross-compilation setup (WSL + `x86_64-pc-windows-gnu`) with MinGW runtime DLLs bundled in `dist/`.

### Fixed

- Standalone TUI launch without MinGW DLLs.
- Recursive TUI resize events.
- Temporary credential copies are deleted after use.
