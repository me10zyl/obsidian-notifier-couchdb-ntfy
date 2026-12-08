# Obsidian Notifier

独立的 Rust/Linux 服务：**Obsidian Self-hosted LiveSync → CouchDB → Markdown 任务 → MySQL → ntfy**。Obsidian 关闭后也能提醒；该服务不安装进 Obsidian，不写回笔记。

## LiveSync 同步方式

- CouchDB 的 `_find` 查询的是单份 JSON 文档，不能把 LiveSync 的笔记元数据和多个 `leaf` 正文分片拼成 Markdown；任务行还可能横跨分片。因此程序只读 CouchDB 的 `_all_docs`，按 `children` 顺序重组后扫描。默认只在内存中处理，不落地 Vault。可设置 `vault_dir`，程序会维护 `<vault_dir>/current` 只读用途的镜像视图；必须用专用目录，不要指向已有 Vault。
- 启动时读取快照；之后轮询 `update_seq`，仅在序列变化时重新分页拉取整个数据库。适合中小 Vault；不是 `_changes` 增量同步。快照拉取前后序列必须一致，缺块、解析失败或 CouchDB 不可达时保留 MySQL 最后成功同步的数据，并暂停新提醒，等待恢复。
- 支持 LiveSync `plain`、`newnote` 和旧版内联 `notes`，包括 raw DEFLATE 压缩、`eden` 分片和 E2EE。支持当前 HKDF 和旧版 AES-GCM 密文，以及加密路径与内联分片。**不支持 chunk pack。** 测试/导入也可使用 `{ "type": "markdown", "path": "Notes/Todo.md", "content": "..." }` 的简单文档。
- [Self-hosted LiveSync](https://github.com/vrtmrz/obsidian-livesync) · [CouchDB `_all_docs`](https://docs.couchdb.org/en/stable/api/database/bulk-api.html#db-all-docs)

## 任务和提醒规则

```markdown
- [ ] TODO 整理报销单 10:00 🛫 2026-08-26 ⏳ 2026-08-27 📅 2026-08-28 🔁 every week ^expenses
- [/] 正在处理 14:30 📅 2026-08-28
- [x] 已完成 14:30 📅 2026-08-28
- [-] 已取消 14:30 📅 2026-08-28
```

- 状态只允许 `[ ]` TODO、`[/]` IN_PROGRESS、`[x]`/`[X]` DONE、`[-]` CANCELLED；仅 TODO 发提醒。必须包含元数据前的 24 小时制 `HH:MM` 或 `H:MM`（`09:00` 与 `9:00` 等同）和至少一个 `YYYY-MM-DD` 日期。支持 🛫 开始、⏳ 计划、📅 截止；有多个日期时分别触发，同一任务同一时刻去重。围栏代码块不扫描。
- 可选 `🔁 every day/week/month/year` 或 `every N days/weeks/months/years`。每个日期独立作为重复计算的起点；月末缺日时取当月最后一天。不支持 `when done` 等完整 Tasks 语法：未知规则原样入库，仅按原始日期提醒，不生成新任务。
- 时区为 YAML 中的 IANA 名称；夏令时不存在的本地时间跳过，重叠时间取第一次。支持配置重启/故障后的补发窗口，超窗不补发。
- 任务状态、日期、删除以最近成功同步的 CouchDB 快照为准。建议加 `^block-id`，修改标题后同一文件内仍能识别为同一任务；无块 ID 时使用路径、标题及同名序号，重命名/移动可能视为新任务。MySQL 记录已投递的 `(task_id, scheduled_at)`，避免正常轮询和重启重复发送；ntfy 已成功接收但来不及写入 MySQL 的极端情况下可能重发。

## 配置与运行

1. 准备已有的 MySQL 账号，授予目标数据库范围的 `CREATE, SELECT, INSERT, UPDATE, DELETE` 权限。服务启动后会自动创建配置指定的数据库（一个 Vault 对应一个库）和两张表；已有库表及数据不会被初始化覆盖。旧库首次升级时会自动添加 `next_notice_time`，该次启动另需目标表的 `ALTER` 权限（或由 DBA 预先执行 `ALTER TABLE obsidian_tasks ADD COLUMN next_notice_time DATETIME NULL;`）。不需要授予全局权限。CouchDB 使用能够读取 LiveSync 数据库的账号。
2. 复制 `config.example.yaml` 为 `config.yaml`，修改三个服务地址和凭据。MySQL 配置为 `url`、`database`、`username`、`password` 四项；`url` 仅填写 `mysql://主机[:端口]`（可附加 `?ssl-mode=required` 等连接参数），数据库名和凭据不要放进 URL。密码直接写入 YAML 字符串，不需要 URL 编码。**升级时需把旧的完整 MySQL DSN 改成这四项。** 建议使用 HTTPS 和受保护的 ntfy 频道；配置文件含凭据，不要提交。
3. 订阅 YAML 中配置的 ntfy topic，然后运行：

```sh
chmod 600 config.yaml
cargo run --locked --release -- --config ./config.yaml
```

服务端在任务到点时直接调用 ntfy，不提前向 ntfy 排程。MySQL 故障会使进程退出，由 systemd 重启；ntfy 故障在补发窗口内重试。

## HTTP 任务查询

默认监听 `127.0.0.1:32575`，可在 YAML 中修改 `http_bind`。`GET /tasks` 返回最近一次成功同步到 MySQL 的任务 JSON 数组，包含 `description`、`next_notice_time`、`status`，以及笔记路径、行号、任务时间、日期和循环规则。接口没有内置认证；若要远程访问，请使用有认证的反向代理或受信网络，不要直接暴露到公网。

```sh
curl 'http://127.0.0.1:32575/tasks?from=2026-08-01&to=2026-09-01&pending=true&exclude_recurring=true&status=TODO'
```

| 参数 | 含义 |
| --- | --- |
| `from` / `to` | 按 `next_notice_time` 筛选，含起点、不含终点。支持按配置时区解析的 `YYYY-MM-DD`（当天零点），或带时区的 RFC 3339 时间（URL 中的 `+` 需写成 `%2B`）。有时间限制时不返回空时间。 |
| `pending` | `true` 仅返回有下次提醒的任务；`false` 仅返回没有下次提醒的任务；不传则两者都返回。 |
| `exclude_recurring` | `true` 排除带非空循环规则的任务（包括未支持的规则）。 |
| `status` | `TODO`、`IN_PROGRESS`、`DONE`、`CANCELLED`，不区分大小写。 |

`next_notice_time` 是最早尚未发送的提醒时刻，可能是补发窗口内已到点的时刻；没有可提醒时刻或状态不是 `TODO` 时为 `null`。MySQL 中按 UTC 存储，API 返回带配置时区偏移的时间，例如 `2026-08-28T09:00:00+08:00`。同步暂停时查询仍可读取最后成功同步的数据，但不会实际发送提醒。

## 打包和 systemd 安装

```sh
./scripts/package.sh                              # x86_64-unknown-linux-gnu
./scripts/package.sh x86_64-unknown-linux-musl     # MUSL 静态构建，需 musl 工具链
# 其他架构需要目标交叉工具链，例如 CARGO=cross ./scripts/package.sh aarch64-unknown-linux-gnu
```

展开 `dist/obsidian-notifier-<target>.tar.gz` 后，在解包目录运行：

```sh
sudo install -m 0755 obsidian-notifier /usr/local/bin/obsidian-notifier
sudo install -d -m 0750 /etc/obsidian-notifier
sudo install -m 0600 config.example.yaml /etc/obsidian-notifier/config.yaml  # 仅首次安装
sudoedit /etc/obsidian-notifier/config.yaml
sudo install -m 0644 obsidian-notifier.service /etc/systemd/system/obsidian-notifier.service
sudo systemctl daemon-reload
sudo systemctl enable --now obsidian-notifier
sudo journalctl -u obsidian-notifier -f
```

需要 systemd ≥ 247（`LoadCredential=`）；服务以动态非 root 用户运行，可选镜像目录应位于 `/var/lib/obsidian-notifier/` 下。修改 YAML 后执行 `sudo systemctl restart obsidian-notifier`。

## 使用 rsync 更新服务器

首次部署仍按上面的 systemd 安装步骤配置服务。后续可运行：

```sh
SSH_HOST=placeholder ./scripts/deploy.sh
```

将 `placeholder` 替换为服务器域名、IPv4 地址或 SSH 别名；非标准端口可设置 `SSH_PORT`。脚本会先调用 `package.sh` 构建并打包，成功后使用本机 `~/.ssh/id_rsa` 以 `root` 登录（服务器仅安装对应公钥），将安装包同步到 `/root/tomcat/obsidian-notifier-couchdb-ntfy/`，并直接解压到该目录，不创建子目录。新二进制会先校验现有 YAML，再替换 `/usr/local/bin/obsidian-notifier` 并执行 `systemctl restart obsidian-notifier.service`；不会上传或覆盖服务器上的配置。若部署 MUSL 包，将 `x86_64-unknown-linux-musl` 作为 `deploy.sh` 的参数。

### LiveSync E2EE

在现有配置的 `couchdb:` 区块添加 `e2ee_passphrase: '你的 LiveSync 加密口令'`。它必须与 Obsidian Self-hosted LiveSync 插件中的 E2EE 口令完全一致，不是 CouchDB 的登录密码。未启用 E2EE 时省略此项，无需修改 Obsidian 的同步设置。

遇到 HKDF 密文时，服务自动读取 `<数据库>/_local/obsidian_livesync_sync_parameters` 获取 `pbkdf2salt`。若读取失败，请确认 LiveSync 已完成初始化，以及 CouchDB 账号和反向代理允许读取此文档。口令错误、缺失分片或密文损坏会使本次同步失败，不覆盖上一份任务数据。

升级二进制、保存配置后，执行 `sudo systemctl restart obsidian-notifier`，用 `sudo journalctl -u obsidian-notifier -f` 查看同步结果。请保持配置文件权限为 `600`，不要提交真实口令。默认不保存解密后的 Markdown 文件；配置 `vault_dir` 会写入明文镜像。任务内容仍会写入 MySQL，提醒内容会发送到 ntfy。

## 测试

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```
