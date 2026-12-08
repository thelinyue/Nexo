# Nexo 项目约定

## 开发与验证

- `.github/workflows/ci.yml` 固定 Rust 1.100.0（含 `rustfmt`、`clippy`）和 Node.js 26.13.1。CI 由 `v*` 标签触发的 Release 调用；普通分支推送不会自动跑这套检查。
- 根目录 Rust 检查：`cargo fmt --all -- --check` → `cargo test --workspace --locked` → `cargo clippy --workspace --all-targets --locked -- -D warnings`。定向用 `cargo test -p nexo-server --locked <测试名片段>`，去掉过滤词即跑整个包。
- 在 `web/` 运行 `npm ci --ignore-scripts` 和 `npm run build`；构建只跑 Vite，不做独立 TypeScript 类型检查。首次跑浏览器测试用 `npx playwright install chromium webkit`。定向示例：`npm run test:e2e -- tests/tunnel.spec.ts --project=desktop-dark`。
- Playwright 在 `127.0.0.1:4173` 构建并预览产物，本机若端口已有服务会复用；业务测试用 `web/tests/api-mocks.ts` 等拦截 API，不启动 Rust Server。按 CI 分开跑 `npm run test:e2e -- --grep-invert "真实复制地址"` 和 `npm run test:e2e -- tests/clipboard.spec.ts --workers=1`。
- Agent 部署命令用 `npm run test:host` 单独验收，不启动浏览器或容器；需要 Python 3、Docker Compose v2 和 `sh`（Windows 通过 `wsl.exe` 调用）。
- 真实 Caddy/转发不在常规浏览器回归范围内。Server Caddy 测试需设置 `NEXO_TEST_CADDY_BIN`，再用 `cargo test -p nexo-server --locked real_caddy -- --ignored --test-threads=1`；部分测试需要 DNS 模块。真实进程与镜像验收见 `docs/network-experience.md`。

## 运行入口与产物

- `crates/nexo-server/src/main.rs` 的 `run`/`router` 接线 Axum API、静态文件和隧道任务。Agent 入口是 `crates/nexo-agent/src/main.rs`；独立节点二进制与 Server 的 `node` 子命令都委托 `nexo_node::run`，Server 内置节点则随 Server 进程运行。跨进程消息改动从 `nexo-protocol` 查起，共享隧道实现位于 `nexo-tunnel`。
- Web 入口是 `web/src/main.tsx`。Server 从磁盘读取静态资源：默认优先找二进制旁的 `web/`，否则找当前工作目录下的 `web/dist`。本地联调先构建 Web，再从仓库根目录运行 Server；显式 `web_dir` 的相对路径以 TOML 所在目录为准。
- Server/Agent 将 `config/*.toml` 对应模板编译进二进制，首次启动时写入 `--data-dir`。本地冒烟用独立数据目录；非空环境变量只覆盖首建管理员的 `NEXO_ADMIN_USERNAME` / `NEXO_ADMIN_PASSWORD`，以及 Agent 的 `NEXO_SERVER_URL` / `NEXO_ENROLLMENT_TOKEN` / `NEXO_DEVICE_NAME`，不会回写 TOML。
- SQLite 新库加载 `migrations/schema.sql`，随后与已有库一样经过 Server 的 `initialize_database` 增量升级；改 schema 时核对两条路径，节点和流量分析也有各自的 SQL 与升级逻辑。
- `web/vite.config.ts` 在构建时读入根目录 `compose.agent.yml`；添加 Agent 页生成的命令从该模板取镜像标签，不用 Web 版本代替。

## 发布规范（硬约束）

- `release-manifest.json` 的 `components` 只列有实际代码变化的 `server`、`agent`、`node`。Web 和数据库迁移归 Server；共享运行时代码影响哪个组件就计入哪个。版本号、发布元数据、文档和锁文件变化不单独触发组件发布。
- 节点运行逻辑、依赖的共享代码、Caddy 或安装/更新助手有实际变化时才发布 `node` 并更新 `node_version`；其他发布沿用最近一次独立节点版本。内置节点显示 Server 版本。
- 不为未变更组件生成镜像、部署包或升级指引。Server、Agent 镜像标签可以不同；部署只拉取并重建本次有变更的服务，保留另一端版本和节点身份。
- `release.py` 校验 `v<版本>` 标签与 Cargo workspace、`web/package.json`、发布清单版本一致；工作流读取 `docs/releases/v<版本>.md`。发布规则可在根目录用 `python3 -m unittest discover -s .github/scripts -p 'test_*.py'` 验证。

## 项目约定

- 关键类型的设计与实现用中文注释说明；面向部署者的错误日志可用清楚的中文。
- 默认不新增 hash、冻结契约、基线或门禁；只有能说明具体失败场景及 Git、版本号、主键、事务、唯一约束、类型和普通测试为何不足时才引入。保留认证、数据安全、不可逆操作及正式发布的现有边界。
