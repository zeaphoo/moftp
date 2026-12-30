# moftp 执行级工作计划（WBS v2）

> 基线：lftp 4.8.1（本机已安装，可做差分测试）。
> 范围：FTP / FTPS（显式+隐式）/ SFTP + 辅助 `file://`；不含 HTTP/HFTP/FISH/BT。
> 配套文档：[`SPEC.md`](SPEC.md)（行为规格、判定表、状态机）、[`TEST_FIXTURES.md`](TEST_FIXTURES.md)（夹具与断言）。

---

## 1. 代码结构与文件级职责

```
moftp/
├── Cargo.toml                       # workspace + 锁定版本
├── rustfmt.toml, clippy.toml
├── docs/
│   ├── PLAN.md                      # 本文档
│   ├── SPEC.md                      # 行为规格
│   ├── TEST_FIXTURES.md             # 测试夹具
│   └── COMPATIBILITY.md             # 最终兼容矩阵（T12.4 产出）
├── crates/
│   ├── moftp-core/
│   │   ├── src/error.rs             # Error 枚举、Result、错误分类（可重试/致命）
│   │   ├── src/types.rs             # Protocol, ConnectionUrl, Entry, EntryKind, Caps
│   │   ├── src/fs.rs                # RemoteFs trait, BoxReader, DynFs
│   │   ├── src/path.rs              # join_remote, normalize_remote, dirname/basename, glob
│   │   ├── src/settings.rs          # Settings/Value/SharedSettings、规范键名与缩写解析
│   │   ├── src/rate.rs              # RateLimiter, copy_limited
│   │   ├── src/local.rs             # LocalFs 后端
│   │   ├── src/progress.rs          # ProgressSink trait、终端/静默实现
│   │   └── tests/contract.rs        # 通用 RemoteFs 契约测试宏/函数
│   ├── moftp-ftp/
│   │   ├── src/lib.rs               # FtpBackend::connect、RemoteFs 实现
│   │   ├── src/tls.rs               # rustls 原生证书、显式/隐式 TLS
│   │   ├── src/parse.rs             # MLSD / POSIX LIST / DOS LIST / fallback 解析器
│   │   └── tests/parse_fixtures.rs  # 真实服务器 LIST 输出样本
│   ├── moftp-sftp/
│   │   ├── src/lib.rs               # SftpBackend::connect、RemoteFs 实现
│   │   ├── src/auth.rs              # 认证决策树（密码/密钥/agent/kbd-int/none）
│   │   ├── src/known_hosts.rs       # known_hosts 校验
│   │   └── src/io.rs                # 可 seek 的 SFTP 读写句柄
│   ├── moftp-transfer/
│   │   ├── src/session.rs           # Session, SessionManager, SessionFactory
│   │   ├── src/ops/mod.rs           # TransferOps 聚合
│   │   ├── src/ops/common.rs        # 临时文件、校验、进度、重试包装
│   │   ├── src/ops/single.rs        # get/get1/put/reget/reput 决策表
│   │   ├── src/ops/batch.rs         # mget/mput 通配展开与并行
│   │   ├── src/ops/pget.rs          # 分块规划、状态文件、合并
│   │   ├── src/ops/mirror/mod.rs    # mirror 入口与选项
│   │   ├── src/ops/mirror/scan.rs   # 双侧递归扫描
│   │   ├── src/ops/mirror/filter.rs # 有序 include/exclude
│   │   ├── src/ops/mirror/plan.rs   # TransferPlan 差异规划
│   │   ├── src/ops/mirror/exec.rs   # 执行器 / dry-run / script
│   │   ├── src/jobs.rs              # JobManager, Job, JobState, cancel
│   │   ├── src/queue.rs             # 每站点串行队列
│   │   └── src/scheduler.rs         # at / repeat 定时执行
│   └── moftp-cli/
│       ├── src/main.rs              # tokio main、panic/signal 安装
│       ├── src/cli.rs               # clap 启动参数
│       ├── src/lang/lexer.rs        # 词法：引号/转义/操作符
│       ├── src/lang/ast.rs          # AST 节点与退出码
│       ├── src/lang/parser.rs       # 语法解析
│       ├── src/lang/exec.rs         # 执行器（条件/后台/组合）
│       ├── src/shell.rs             # REPL、命令注册表、命令分发
│       ├── src/commands/mod.rs      # Command trait 与所有命令注册
│       ├── src/commands/fs.rs       # 目录/文件管理命令
│       ├── src/commands/xfer.rs     # get/put/mget/mput/pget/mirror 命令
│       ├── src/commands/jobs.rs     # 作业/队列命令
│       ├── src/commands/builtin.rs  # alias/eval/source/set/bookmark 等
│       ├── src/config.rs            # rc、书签、历史、状态目录
│       └── src/complete.rs          # rustyline 补全器
└── tests/
    ├── server_matrix.sh             # 启动/停止测试服务器
    ├── contract.rs                  # Backend × RemoteFs 契约测试
    ├── e2e.rs                       # 端到端场景
    └── diff_vs_lftp.sh              # 与真实 lftp 差分
```

## 2. 公共 API 契约（所有工作包的接口基准）

```rust
// moftp-core
pub type DynFs = Arc<dyn RemoteFs>;
pub type BoxReader = Pin<Box<dyn AsyncRead + Send + Unpin>>;
pub type SharedSettings = Arc<RwLock<Settings>>;

#[async_trait] pub trait RemoteFs: Send + Sync + 'static { /* 见 SPEC.md §1 */ }

pub struct TransferStats { pub bytes: u64, pub total: Option<u64>, pub elapsed: Duration }
pub trait ProgressSink: Send + Sync {
    fn start(&self, label: &str, total: Option<u64>);
    fn update(&self, label: &str, bytes: u64);
    fn finish(&self, label: &str, ok: bool);
}

// moftp-transfer
pub struct Session { pub url: ConnectionUrl, pub fs: DynFs, pub cwd: RwLock<String>, pub lcwd: PathBuf }
pub struct SessionManager { /* sites: Vec<Arc<Session>>, current: usize, settings, limiter, progress */ }

pub struct GetOpts { pub output: Option<PathBuf>, pub base: Option<PathBuf>,
    pub continue_: bool, pub remove_source: bool, pub erase_target: bool,
    pub ascii: bool, pub parallel: usize, pub source_region: Option<(u64, u64)>,
    pub target_position: Option<u64> }

pub struct MirrorOpts { pub reverse: bool, pub delete: bool, pub delete_excluded: bool,
    pub delete_first: bool, pub continue_: bool, pub only_newer: bool,
    pub only_missing: bool, pub only_existing: bool, pub ignore_time: bool,
    pub ignore_size: bool, pub transfer_all: bool, pub recursion: RecursionMode,
    pub no_empty_dirs: bool, pub no_symlinks: bool, pub dereference: bool,
    pub no_perms: bool, pub filters: Vec<FilterRule>, pub parallel: usize,
    pub pget_n: Option<usize>, pub newer_than: Option<Cutoff>, pub older_than: Option<Cutoff>,
    pub size_range: Option<(Option<u64>, Option<u64>)>, pub dry_run: bool,
    pub script: Option<Option<PathBuf>>, pub log: Option<PathBuf>, pub verbose: u8,
    pub max_errors: Option<usize>, pub on_change: Option<String>, pub loop_: bool,
    pub remove_source_files: bool, pub remove_source_dirs: bool }

pub struct TransferPlan {
    pub create_dirs: Vec<PlanDir>,
    pub transfers: Vec<PlanTransfer>,
    pub deletes: Vec<String>,
    pub symlinks: Vec<PlanSymlink>,
    pub skipped: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)] pub enum JobState { Queued, Running, Done, Failed, Stopped }
pub struct Job { pub id: usize, pub label: String, pub state: JobState,
    pub stats: TransferStats, pub cancel: CancellationToken }

// moftp-cli
#[async_trait] pub trait Command: Send + Sync {
    fn name(&self) -> &'static str;
    fn aliases(&self) -> &'static [&'static str] { &[] }
    fn help(&self) -> &'static str;
    async fn run(&self, ctx: &mut CommandCtx, args: &[String]) -> CommandResult;
}
```

---

## 3. 原子工作包（WBS）

> 每个工作包满足第 5 节 DoD 才算完成。括号内为前置依赖。

### T0 工程基础设施

| ID | 目标 | 文件 | 关键要求 / 验收 |
|---|---|---|---|
| **T0.1** | Workspace 与依赖锁定 | `Cargo.toml`, `Cargo.lock` | 修正脚手架：移除未使用的 `russh-keys` 0.49、确认 `russh 0.66` feature 组合可编译；`cargo build --workspace` 通过；依赖树不含 HTTP 客户端 crate。 |
| **T0.2** | 格式化/静态检查/CI | `rustfmt.toml`, `clippy.toml`, `.github/workflows/ci.yml` | `cargo fmt --check`、`cargo clippy --workspace -- -D warnings`、单测与集成测试分层执行；CI 不依赖外部网络服务器（仅本地起的容器/进程）。 |

### T1 Core 抽象、配置与本地后端

| ID | 目标 | 文件 | 关键要求 / 验收 |
|---|---|---|---|
| **T1.1** | 错误模型与错误分类 | `core/src/error.rs` | `Error` 增补 `is_retryable()`、`code()`（脚本退出码映射）；断言：`Timeout/Connect/Io(Reset)` 可重试，`Auth/PermissionDenied/Unsupported` 不可重试。 |
| **T1.2** | 类型与 URL 解析 | `core/src/types.rs` | 修正脚手架中 `parse_authority` 与 IPv6 端口解析；覆盖 ≥20 组 URL：`ftp/ftps/ftpes/sftp/file`、裸 host、`user:pass@`、`%40`、`[::1]:9900`、`redacted()` 不泄露密码、`key()` 无密码。 |
| **T1.3** | 远程路径与 glob | `core/src/path.rs` | 单元测试 ≥20 组：`.`/`..`/根/尾部斜杠/空格/中文；`glob_match` 支持 `* ? [] **`、单段匹配嵌套、大小写开关、`has_glob`；`split_words` 处理引号与转义。 |
| **T1.4** | Settings 规范键名与缩写 | `core/src/settings.rs` | 将脚手架键名对齐 lftp 规范（`default-protocol`→`cmd:default-protocol`、`prompt`→`cmd:prompt`、`xfer:rate-limit`→`net:limit-rate` 等，旧键保留为别名）；支持 `set -a`/`set -d`、大小写不敏感、**前缀/后缀缩写唯一解析**（如 `set pas`→`ftp:passive-mode` 无歧义时成功，歧义时报错）；支持 `K/M/G` 与布尔 `yes/no/on/off`。 |
| **T1.5** | 限流器与复制循环 | `core/src/rate.rs` | `RateLimiter` 用 `std::sync::Mutex` 无跨 await 持锁；`set_rate` 可热更新；10 并发任务下 1 MiB / 100 KiB/s 总耗时落在 `[8s, 14s]`（单测用虚拟时钟或短数据比例验证，避免 CI 抖动）。 |
| **T1.6** | LocalFs 契约测试 | `core/src/local.rs`, `core/tests/contract.rs` | 修正 `write_from` 临时文件原子替换；编写通用 `run_fs_contract(fs, fixture)`，被 `LocalFs`/`FtpBackend`/`SftpBackend` 共用，覆盖 SPEC §1 全部方法。 |
| **T1.7** | 进度与输出通道 | `core/src/progress.rs` | `ProgressSink` 双实现：`TerminalProgress`（indicatif，单/多任务）与 `SilentProgress`（`-c`/`-f`/非 TTY）；与 REPL 共享串行输出锁，避免重绘冲突。 |

### T2 FTP / FTPS 后端

| ID | 目标 | 文件 | 关键要求 / 验收 |
|---|---|---|---|
| **T2.1** | 连接、TLS、FEAT、登录 | `ftp/src/lib.rs`, `ftp/src/tls.rs` | `ftp://` / `ftpes://`（AUTH TLS→PBSZ 0→PROT P）/ `ftps://`（隐式 990）；rustls + native certs，支持 `ssl:ca-file`、`ssl:verify-certificate=false`；匿名登录取 `ftp:anon-user`/`ftp:anon-pass`；`TYPE I`、`OPTS UTF8 ON`；FEAT 解析填充 `Caps`；`ftp:ssl-force` 但无 AUTH TLS 时明确报错。 |
| **T2.2** | 目录列表解析器 | `ftp/src/parse.rs`, `ftp/tests/parse_fixtures.rs` | 优先级 `MLSD → POSIX LIST → DOS LIST → fallback`；每类 ≥5 条真实服务器 fixture（含符号链接 `->`、空白/中文文件名、DOS `<DIR>`、EPLF、无权限行）；解析结果含 size/mtime/perms/kind/link_target；不可解析行降级 `Unknown` 不 panic。 |
| **T2.3** | 元数据与文件操作 | `ftp/src/lib.rs` | `pwd/cwd/cdup/stat/mkdir(parents)/rmdir/remove/rename/chmod(SITE CHMOD)/symlink(SITE SYMLINK)/size/mdtm/quote/site`；`cwd` 缓存与 `pwd` 同步；含尾部斜杠或绝对路径被拒时按 SPEC §5.1 回退。 |
| **T2.4** | 数据通道读写 | `ftp/src/lib.rs` | `read_range` 持有 `OwnedMutexGuard` + `TransferStream`，`offset>0` 发 `REST`；`write_from` 按 `Caps.rest_upload` 选 `REST+STOR` 或 `APPE`；超时与 `ABOR` 清理（SPEC §5.2）；路径含空格/中文/`#` 正确；通过 `run_fs_contract`。 |
| **T2.5** | 主动模式与 IPv6 | `ftp/src/lib.rs` | `ftp:passive-mode=false` 用 `EPRT`/`PORT`；`ftp:prefer-epsv=false` 强制 `PASV`；IPv6 仅 `EPSV`/`EPRT`；PASV 地址与连接主机不符时按 `ftp:fix-pasv-address` 决定拒绝或回连原主机。 |

### T3 SFTP 后端

| ID | 目标 | 文件 | 关键要求 / 验收 |
|---|---|---|---|
| **T3.1** | SSH 会话与认证 | `sftp/src/auth.rs`, `sftp/src/known_hosts.rs` | 按 SPEC §5.3 决策树依次尝试：`none → 指定密钥 → agent → 密码 → kbd-int`；支持加密私钥口令（交互提示/环境变量）；`known_hosts` 校验（默认开），`sftp:auto-confirm` 可跳；主机密钥不匹配明确拒绝；通过 `russh 0.66`。 |
| **T3.2** | SFTP 文件操作 | `sftp/src/lib.rs` | `SftpSession::new(channel.into_stream())`；实现 `pwd`（canonicalize(".")）、`cwd`、`list`（`read_dir` + `metadata`/`symlink_metadata`）、`stat`、`mkdir(parents)`、`rmdir`、`remove`、`rename`、`chmod`、`chown`、`symlink`、`readlink`、`size`、`mdtm`；通过 `run_fs_contract`。 |
| **T3.3** | Range IO 与写入 | `sftp/src/io.rs` | `read_range` 打开 `OpenFlags::READ` + `seek(offset)` + `take(limit)`；`write_from(offset)` 用 `WRITE|CREATE`（`offset==0` 加 `TRUNCATE`）+ `seek(offset)`；`sftp:size-read`/`sftp:size-write` 控制请求分块；`sftp:max-packets-in-flight` 限制并发。 |
| **T3.4** | 会话保活与重连 | `sftp/src/lib.rs` | `noop` 发送 keepalive；`reconnect` 重建 russh 会话与 SFTP 子系统，不丢失外层 `Arc<dyn RemoteFs>` 身份；断连后错误被分类为可重试。 |

### T4 单文件传输与断点续传

| ID | 目标 | 文件 | 关键要求 / 验收 |
|---|---|---|---|
| **T4.1** | 传输内核 | `transfer/src/ops/common.rs` | `transfer_file(reader, writer, stats, limiter, progress, cancel)`；`xfer:use-temp-file` 时写临时文件并原子 rename；成功 `-e` 删目标 / `-E` 删源；完成后 `size` 校验（`xfer:verify` 时哈希）；失败清理临时文件。 |
| **T4.2** | `get` / `get1` / `reget` | `transfer/src/ops/single.rs` | 严格按 SPEC §5.4 判定表处理 `Caps.rest_download × local_size vs remote_size`；`-o`/`-O`/`-c`/`-e`/`-E`/`-a`/`--source-region`/`--target-position`；`L>=R` 时提示 `already downloaded` 且 0 字节传输。 |
| **T4.3** | `put` / `reput` | `transfer/src/ops/single.rs` | 按 SPEC §5.5 判定表；`local_size < remote_size` 拒绝覆盖；`caps.rest_upload` 为假且 `offset>0` 时用 `APPE` 并校验最终大小。 |
| **T4.4** | 可靠重试包装 | `transfer/src/ops/common.rs` | `with_retry(op, policy)`：按 `net:max-retries` + `net:reconnect-interval-base/multiplier/max` 退避；每次重试重新计算 offset（基于目标文件当前大小）；`is_retryable()==false` 立即失败。 |

### T5 批量传输与单文件并行 pget

| ID | 目标 | 文件 | 关键要求 / 验收 |
|---|---|---|---|
| **T5.1** | `mget` / `mput` | `transfer/src/ops/batch.rs` | 远程 glob 通过 `list(dir)` + `glob_match` 展开，本地 glob 用 `walkdir`/`globset`；`-d` 保持相对目录、`-P N` 文件级并行、`-c`、`-O`；无匹配时按 lftp 输出 `No such file` 并返回非零。 |
| **T5.2** | pget 分块与状态文件 | `transfer/src/ops/pget.rs` | SPEC §5.6：chunk 数 `min(n, max(1, size / pget:min-chunk-size))`；状态文件 `<local>.lftp-pget-status` 格式 `version size nchunks [done_i ...]`；写入时 fsync/原子替换。 |
| **T5.3** | pget 执行、续传与降级 | `transfer/src/ops/pget.rs` | N 条独立登录连接并发 `read_range(start, len)` 写各分块临时文件 → 顺序合并 → 原子 rename → 删除状态文件；`-c` 只续未完成 chunk；`!caps.parallel || !caps.rest_download` 降级单连接并提示；最终校验 SHA256/大小。 |

### T6 mirror 双向增量同步

| ID | 目标 | 文件 | 关键要求 / 验收 |
|---|---|---|---|
| **T6.1** | 选项解析 | `cli/src/commands/xfer.rs`, `transfer/src/ops/mirror/mod.rs` | SPEC §5.7 全量选项：`-R/-c/-e/--delete-excluded/--delete-first/-n/-r/--recursion/-i/-x/-I/-X/*-from/-P/--use-pget-n/--dry-run/--script/--log/-v/--no-perms/--no-symlinks/-L/-a/-N/--older-than/--size-range/--no-empty-dirs/--max-errors/--on-change/--loop/--Remove-source-files/--Move`；冲突选项互斥报错。 |
| **T6.2** | 双侧递归扫描 | `transfer/src/ops/mirror/scan.rs` | 统一 `DirNode { path, entries, symlink_target, error }`；按 `--recursion` 与 `-r` 控制深度；符号链接 `-L` 解引用（含环检测）；目录列表可走 `cache:enable`；扫描错误按 `--max-errors` 收集。 |
| **T6.3** | 过滤引擎 | `transfer/src/ops/mirror/filter.rs` | 按参数出现顺序依次匹配（SPEC §5.8）；正则用 `regex` crate，glob 用 `globset`；目录匹配时追加 `/`；`-*-from=FILE` 逐行读（忽略空行与 `#`）；返回 `Include/Exclude/NoMatch`。 |
| **T6.4** | 差异规划器 | `transfer/src/ops/mirror/plan.rs` | 按 SPEC §5.9 判定表产出 `TransferPlan`；`--delete` / `--delete-excluded` / `--only-missing` / `--only-existing` / `--transfer-all` / `-n` / `--upload-older` / `-N` / `--size-range`；`-e` 目录后处理与 `--delete-first`。 |
| **T6.5** | 执行器与输出模式 | `transfer/src/ops/mirror/exec.rs` | `parallel` 信号量控制并发文件传输；`--use-pget-n`、`-c`、`--max-errors`、`--on-change`、`--loop`；`--dry-run`/`--script` 输出等价命令序列但不改文件；`--log` 追加；`-a`/`-p` 权限与 chown；`--Remove-source-*`/`--Move`。 |

### T7 任务队列与后台作业

| ID | 目标 | 文件 | 关键要求 / 验收 |
|---|---|---|---|
| **T7.1** | JobManager 核心 | `transfer/src/jobs.rs` | SPEC §6 状态机；`CancellationToken`（`tokio_util` 或自实现 watch）；`submit(label, future)` 返回 id；`cancel` 传播到传输流并触发清理；`stats` 实时更新。 |
| **T7.2** | 后台 shell 语法 | `cli/src/lang/exec.rs`, `cli/src/commands/jobs.rs` | `&`（后台）、`( ... ) &`（组合后台）、`jobs [-l]`、`wait [id]`、`fg`、`kill <id>|all`、`^Z`/`suspend`；输出含编号/命令/状态/进度。 |
| **T7.3** | 每站点队列 | `transfer/src/queue.rs` | `queue <cmd>` 顺序执行、`-n idx` 插入、`-d/-m` 删除/移动、`queue stop`/`start`/无参状态；队列项捕获提交时的 cwd/slot，不随后续 `cd` 改变。 |
| **T7.4** | 定时任务 | `transfer/src/scheduler.rs` | `at <time> -- <cmd>`（支持 `HH:MM`、`now+Nm/Nh/Nd`、`week ago` 等子集）；`repeat [-d delay] <cmd>`；可由 `kill` 取消。 |
| **T7.5** | 全局并发/限流/退出 | `transfer/src/jobs.rs`, `cli/src/shell.rs` | `net:connection-limit` 与 `xfer:parallel` 双层信号量；`RateLimiter` 全局共享；退出时按 `exit [bg|kill|code]` 处理未完成任务，默认等待后台作业完成。 |

### T8 命令解析器与脚本引擎

| ID | 目标 | 文件 | 关键要求 / 验收 |
|---|---|---|---|
| **T8.1** | 词法与 AST | `cli/src/lang/{lexer,ast,parser}.rs` | SPEC §2 EBNF：`;`、`&&`、`||`、`&`、`()`、`'...'`、`"..."`、`\`、换行续行；AST 节点 `Sequence/And/Or/Background/Group/Simple`；错误定位（行/列）。 |
| **T8.2** | 命令注册表 | `cli/src/commands/mod.rs`, `cli/src/shell.rs` | `Command` trait 注册表；命令名唯一前缀缩写；`alias` 展开（递归深度上限 16）；`command` 跳过别名；`help [cmd]` 从注册表自动生成。 |
| **T8.3** | 控制流执行 | `cli/src/lang/exec.rs` | `&&`/`||` 短路基于退出码；`&` 提交到 JobManager；`()` 组合在子上下文执行；`last_exit_code` 影响 `exit` 无参退出码；输出重定向/管道 `>file`/`|cmd` 为 P2。 |
| **T8.4** | CLI 启动参数 | `cli/src/cli.rs` | `-e`/`-c`/`-f`/`-p`/`-u`/`-d`/`--norc`/`--version`/`--help`/位置 `site`；`-f -` 读 stdin；脚本模式自动 `interactive=false` 并按退出码退出。 |
| **T8.5** | Shell 内建 | `cli/src/commands/builtin.rs` | `alias`/`unalias`/`command`/`eval [-f fmt]`/`source`/`glob [-f|-d|-a|--exist|--not-exist]`/`echo [-n]`/`sleep`/`exit [bg|top|parent|kill] [code]`/`history`/`version`/`help`/`set`/`unset`。 |

### T9 REPL、补全、历史、配置与书签

| ID | 目标 | 文件 | 关键要求 / 验收 |
|---|---|---|---|
| **T9.1** | rc 配置加载 | `cli/src/config.rs` | 按序 `/etc/moftp.conf` → `~/.moftrc` → `${XDG_CONFIG_HOME:-~/.config}/moftp/rc`；`--norc` 跳过；rc 中支持 `set`/`alias`/`bookmark`。 |
| **T9.2** | REPL 与 prompt | `cli/src/shell.rs`, `cli/src/complete.rs` | rustyline 19；`cmd:prompt` 占位符展开（`\u \h \p \s \@`）；SIGINT 中止当前输入而不退出；历史持久化至 `${XDG_DATA_HOME:-~/.local/share}/moftp/history`，大小受 `cmd:history-size` 限制。 |
| **T9.3** | 异步补全 | `cli/src/complete.rs` | 命令名、别名、书签、`set` 变量名、本地路径、远程路径（异步 `list` 并缓存，`cmd:remote-completion` 控制）；补全候选按 `\t` 对齐。 |
| **T9.4** | 书签管理 | `cli/src/config.rs` | `bookmark add <name> [loc]`/`del`/`list`/`edit`/`import`；存储 `${XDG_DATA_HOME:-~/.local/share}/moftp/bookmarks`（`name\turl`）；`open <name>` 与 `bm:<name>/path` 解析；`bmk:save-passwords` 默认 false，不写明文密码。 |
| **T9.5** | 进度与终端适配 | `core/src/progress.rs`, `cli/src/shell.rs` | TTY 下显示速率/百分比/ETA；非 TTY 或 `-q` 静默；与 rustyline 通过 `suspend`/`resume` 协调；`cmd:show-status` 控制周期状态行。 |

### T10 远程文件管理与查询命令

| ID | 目标 | 文件 | 关键要求 / 验收 |
|---|---|---|---|
| **T10.1** | 列表命令族 | `cli/src/commands/fs.rs` | `ls`/`rels`/`cls`/`nlist`/`renlist`；`ls` 透传服务器格式或本地 `-l`，`cls` 完全本地格式化（`-1 -a -B -d -F -h -l -q -s -i -I -D --sort --time-style`）；`cmd:ls-default`/`cmd:cls-default` 默认选项；列表缓存由 `cache` 控制。 |
| **T10.2** | 路径导航 | `cli/src/commands/fs.rs` | `cd`/`cd -`/`cdup`/`lcd`/`lcd -`/`lpwd`/`pwd [-p]`；每会话维护 cwd 历史栈；`cd` 到文件报错。 |
| **T10.3** | 文件变更 | `cli/src/commands/fs.rs` | `mkdir [-p] [-f]`、`rmdir`、`rm [-r] [-f]`、`mrm`、`mv`、`mmv [-O dir]`、`ln [-s]`、`chmod`（八进制 + 符号模式 `u+x,go-w` 解析器）、`chown`（SFTP，`user[:group]`）。 |
| **T10.4** | 查询与协议命令 | `cli/src/commands/fs.rs` | `cat`/`zcat`/`more`/`zmore`、`du`（`-a -b -c -d -F -h -s --exclude`）、`find [-d N] [-l]`、`size`、`mdtm`、`cache stat/on/off/flush/size/expire`、`quote`、`site`、`debug [level|off]`（密码脱敏）。 |

### T11 可靠性、编码、日志与安全

| ID | 目标 | 文件 | 关键要求 / 验收 |
|---|---|---|---|
| **T11.1** | 异常分类与重试 | `core/src/error.rs`, `transfer/src/ops/common.rs` | 按 SPEC §8 分类；所有网络命令统一经重试包装；认证/权限错误快速失败并给出中文/英文明确提示。 |
| **T11.2** | 编码转换 | `cli/src/commands/fs.rs`, `core/src/types.rs` | 引入 `encoding_rs`；`ftp:charset`/`sftp:charset`/`file:charset`/`cmd:encoding`；GBK/Shift_JIS 文件名双向转码；非法字节序列降级 `lossy` 不崩溃。 |
| **T11.3** | 日志与调试 | `cli/src/main.rs`, `core/src/progress.rs` | `tracing-subscriber` + `debug 0..3` + `log:enabled`/`log:file`；`debug` 输出 FTP/SFTP 协议行（密码与 `PASS`/私钥内容脱敏）。 |
| **T11.4** | 信号与清理 | `cli/src/main.rs`, `transfer/src/jobs.rs` | SIGINT/SIGTERM 触发 `cancel_all` → 关闭数据流 → 清理所有 `.moftp-tmp-*` 与 pget 分块临时文件 → 退出码 130/143；Ctrl-C 在 REPL 中不终止进程。 |

### T12 集成测试与差分验收

| ID | 目标 | 文件 | 关键要求 / 验收 |
|---|---|---|---|
| **T12.1** | 测试服务器编排 | `tests/server_matrix.sh` | 按 `TEST_FIXTURES.md` §1 一键启停 pyftpdlib（正常/无 REST/无 MLSD/故障注入）、vsftpd（TLS）、pure-ftpd、隔离 sshd（密码+公钥）。 |
| **T12.2** | 后端契约测试 | `tests/contract.rs` | `{LocalFs, FTP, FTPS显式, FTPS隐式, SFTP}` × `RemoteFs` 全方法 + 中文/空格文件名 + 大文件 + 断点，全部通过。 |
| **T12.3** | E2E 场景 | `tests/e2e.rs` | 按 `TEST_FIXTURES.md` §4 的 6 组场景分别在 FTP 与 SFTP 上跑通并断言文件树 SHA256。 |
| **T12.4** | lftp 差分与兼容性文档 | `tests/diff_vs_lftp.sh`, `docs/COMPATIBILITY.md` | 同一脚本跑 `lftp` 与 `moftp`，对比 `mirror --dry-run` 输出、文件树 SHA256、退出码；产出命令与 `set` 变量支持矩阵，标注降级与偏差。 |

---

## 4. 依赖与关键路径

```
T0.1 ─┬─ T1.1..T1.7 ─┬─ T2.1..T2.5 ─┐
      │               └─ T3.1..T3.4 ─┼─ T4.1..T4.4 ─┬─ T5.1..T5.3 ─┐
      │                               │               └─ T6.1..T6.5 ─┤
      └─ T8.1..T8.5 ──────────────────┴─ T7.1..T7.5 ─────────────────┤
                                                                      ├─ T9.1..T9.5
                                       T10.1..T10.4 ──────────────────┤
                                       T11.1..T11.4 ──────────────────┴─ T12.1..T12.4
```

**关键路径**：`T1 → T2/T3 → T4 → T6 → T7/T8 → T12`。
**可并行**：T2 与 T3；T8.1–8.2 与 T2/T3；T9.1/T9.4 与 T4；T10 与 T6；T11.2 与 T6。

## 5. 完成定义（DoD）与提交规范

一个工作包只有满足以下全部条件才算 Done：
1. 代码编译通过，`cargo fmt --check` 与 `cargo clippy -p <crate> -- -D warnings` 通过。
2. 每条验收断言有对应的**自动化单元测试或集成测试**（不允许仅靠手工验证）。
3. 涉及用户可见行为的，同步更新 `docs/COMPATIBILITY.md` 状态。
4. 若引入新的 `set` 变量或命令，写入 SPEC.md 对应章节。
5. 提交粒度：一个 WBS 工作包 = 1~3 个 commit，commit message 以 `T#.#: ` 开头。

## 6. 评审检查点

| 检查点 | 对应 WBS | 验收方式 |
|---|---|---|
| CP1 双协议打通 | T0–T3 | `cargo test -p moftp-core -p moftp-ftp -p moftp-sftp` + 契约测试全绿 |
| CP2 脚本可用 | T4 + T8 + T10 | `moftp -c` 在 FTP/SFTP 上完成完整管理+传输脚本 |
| CP3 传输可靠 | T5 + T6 + T11.1/11.4 | 故障注入续传、pget、mirror 幂等与差分 dry-run |
| CP4 完整产品 | T7 + T9 + T11 + T12 | 全 E2E 与 lftp 差分验收通过 |
