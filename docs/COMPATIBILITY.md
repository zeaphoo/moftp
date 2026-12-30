# moftp 兼容性与差分验收报告（T12.4）

> 基线：`lftp 4.9.3`（本机 `/usr/bin/lftp`）。
> 本项目范围：FTP / FTPS（显式 `ftpes://` + 隐式 `ftps://`）/ SFTP + 辅助 `file://`。
> 本文由 `tests/diff_vs_lftp.sh`、`tests/contract.rs`、`tests/e2e.rs` 的真实运行结果生成，同步 `docs/SPEC.md` §9 的已知偏差清单。

---

## 1. 测试环境与服务器矩阵

| 编号 | 服务端 | 实现 | 能力 / 降级 |
|---|---|---|---|
| S1 | pyftpdlib 标准 | `tests/servers/pyftpd_std.py` | FEAT/MLSD（含 `unix.mode*`）/SIZE/MDTM/REST STOR/EPSV/PASV、被动/主动 |
| S2 | pyftpdlib 降级 | `tests/servers/pyftpd_legacy.py` | 禁用 MLSD/MLST/REST/SIZE/MDTM，返回 POSIX+DOS 混合 LIST |
| S3 | 故障注入代理 | `tests/servers/fault_proxy.py` | PASV/EPSV 重写、按字节切断数据连接、限速、`--disable-cmd`、连接计数日志 |
| S4 | pyftpdlib TLS 显式 | `tests/servers/pyftpd_tls.py --mode explicit` | 替代未安装的 vsftpd（`AUTH TLS` → `PBSZ 0` → `PROT P`） |
| S5 | pyftpdlib TLS 隐式 | `tests/servers/pyftpd_tls.py --mode implicit` | 替代未安装的 pure-ftpd `--tls=2`（高端口 21005，非 990） |
| S6 | 隔离 OpenSSH sshd | `/usr/sbin/sshd` + `internal-sftp` | 公钥 + `known_hosts`；无系统测试用户密码，密码认证用例 SKIP |
| S7 | LocalFs | `moftp-core` | 契约基线 |

一键启停：`tests/server_matrix.sh {start|stop|status|env|reset|run}`；端口默认 21001–21005 / 22001，冲突时自动分配空闲端口；退出时 `trap` 杀掉全部子进程并删除 `MOFTP_TEST_ROOT`（默认 `/tmp/moftp`）。

---

## 2. 命令支持矩阵（76 个命令）

分级定义：**P0** = lftp 常用核心命令且已实现并通过真实服务端验收；**P1** = 已实现、功能完整但差分/极端场景有记录偏差；**P2** = 已实现但属增强/边缘功能或输出格式偏差；**不支持** = 明确不实现或语法未支持。

| 分组 | 支持级别 | 命令 |
|---|---|---|
| 连接与会话 | P0 | `open`, `close`, `reopen`, `session`, `slot`, `user`, `bye`/`exit` |
| 目录与列表 | P0 | `ls`, `cd`, `cdup`, `pwd`, `lcd`, `lpwd`, `mkdir`, `rmdir`, `rm`, `du`, `find` |
| 目录与列表 | P1 | `cls`, `rels`, `nlist`, `renlist`（`ls` 默认不显示点文件/符号链接事实依赖服务端 MLSD，见 §4） |
| 文件管理 | P0 | `get`, `put`, `mget`, `mput`, `pget`, `mirror`, `upload`, `download` |
| 文件管理 | P1 | `reget`, `reput`, `mv`, `mmv`, `mrm`, `cat`, `zcat`, `more`, `zmore`, `size`, `mdtm`, `chmod`, `ln` |
| 文件管理 | P2 | `chown`（仅 SFTP；FTP 返回 `Unsupported`） |
| 作业与调度 | P0 | `jobs`, `wait`, `kill`, `queue`, `start`, `stop`, `bg`, `fg` |
| 作业与调度 | P2 | `at`, `repeat`（仅基础时间与间隔表达式） |
| 脚本与内建 | P0 | `set`, `unset`, `alias`, `unalias`, `command`, `eval`, `source`, `glob`, `echo`, `help`, `version`, `builtins` |
| 脚本与内建 | P2 | `sleep`, `history`（REPL 历史持久化）、`cache` |
| 协议调试 | P1 | `quote`, `site`, `debug` |
| **不支持（P2 延期）** | — | 输出重定向 `>`、管道 `\|`（明确报错 `pipes and redirections are not supported yet (P2)`） |
| **不支持（排除）** | — | `fxp`/`fxpget`/`fxpput`、`hftp`/`http`/`https`、`fish`、`bt`/`seed`/`leech`、`mode z`（压缩）、代理命令、Lua 模块（`lftp` 专有） |

启动参数：`-c`, `-f`（含 `-f -`）、`-e`, `-p`, `-u user[,pass]`, `-d`, `--norc`, `--env-password`, `--version`, `--help`, 位置 `site`。退出码：`0`/`1`/`2`/`130`/`143` 与 SPEC §3 一致。

---

## 3. `set` 变量支持矩阵（`set -a` 共 147 个键）

`Settings` 支持规范键名、大小写不敏感、唯一前缀/后缀缩写（如 `set pas` → `ftp:passive-mode`）、`yes/no/on/off/true/false` 与 `K/M/G` 速率/大小后缀；`set -a` 全量输出、`set -d` 默认值、`unset` 恢复默认。

| 命名空间 | 级别 | 代表键与说明 |
|---|---|---|
| `cmd:*` | P0 | `cmd:prompt`, `cmd:default-protocol`, `cmd:fail-exit`, `cmd:interactive`, `cmd:ls-default`, `cmd:cls-default`, `cmd:trace`, `cmd:verbose`, `cmd:encoding`, `cmd:history-size`, `cmd:parallel`, `cmd:queue-parallel`, `cmd:verify-host`, `cmd:verify-path` |
| `cmd:*` | P2 | `cmd:at-*`（`at-finish`/`at-exit`/`at-queue-finish` 等钩子仅存储/显示，未触发外部命令）、`cmd:save-cwd-history`, `cmd:remote-completion`, `cmd:show-status`, `cmd:set-term-status` |
| `ftp:*` | P0 | `ftp:passive-mode`, `ftp:prefer-epsv`, `ftp:fix-pasv-address`, `ftp:ssl-force`, `ftp:ssl-allow`, `ftp:use-mlsd`, `ftp:use-feat`, `ftp:use-size`, `ftp:use-mdtm`, `ftp:use-site-chmod`, `ftp:use-utf8`, `ftp:use-abor`, `ftp:rest-stor`, `ftp:charset`, `ftp:timezone`, `ftp:anon-user`, `ftp:anon-pass` |
| `ftp:*` | P2 | `ftp:auto-passive-mode`, `ftp:sync-mode`, `ftp:list-options`, `ftp:waiting-150-timeout`, `ftp:nop-interval`, `ftp:abor-max-wait` 等（部分仅接受/持久化，未改变协议行为） |
| `sftp:*` | P0 | `sftp:auto-confirm`, `sftp:charset`, `sftp:size-read`, `sftp:size-write`, `sftp:max-packets-in-flight`, `sftp:protocol-version` |
| `sftp:*` | P2 | `sftp:connect-program`, `sftp:server-program`, `sftp:use-full-path`（公钥认证由内建 russh 实现，不启动外部 `ssh`） |
| `ssl:*` | P0 | `ssl:ca-file`, `ssl:verify-certificate`, `ssl:check-hostname`, `ssl:use-sni` |
| `ssl:*` | P2 | `ssl:cert-file`, `ssl:key-file`（客户端证书认证未实现）、`ssl:crl-file`, `ssl:priority` |
| `net:*` | P0 | `net:max-retries`, `net:reconnect-interval-base/multiplier/max`, `net:connection-limit`, `net:timeout`, `net:limit-rate`, `net:limit-total-rate` |
| `net:*` | P2 | `net:idle`, `net:socket-buffer`, `net:persist-retries`, `net:limit-max`, `net:limit-total-max`, `net:connection-limit-timer`, `net:dns-order` |
| `xfer:*` | P0 | `xfer:use-temp-file`, `xfer:parallel`, `xfer:timeout`, `xfer:verify`, `xfer:buffer-size`, `xfer:disk-full-fatal` |
| `xfer:*` | P2 | `xfer:make-backup`, `xfer:keep-backup`, `xfer:backup-suffix`, `xfer:auto-rename`, `xfer:clobber`, `xfer:temp-file-name`, `xfer:eta-period`, `xfer:rate-*` |
| `mirror:*` | P0/P1 | 接受并持久化全部 `mirror:*` 键；`mirror:only-newer`, `mirror:exclude-regex`, `mirror:include-regex`, `mirror:order`, `mirror:parallel`, `mirror:use-pget-n`, `mirror:set-permissions`, `mirror:require-source` 等已生效；`mirror:sort-by`, `mirror:skip-noaccess`, `mirror:delete` 等仅部分映射 |
| `pget:*` | P0 | `pget:default-n`, `pget:min-chunk-size`, `pget:save-status` |
| `cache:*` | P1 | `cache:enable`, `cache:expire`, `cache:size`, `cache:cache-empty-listings`, `cache:expire-negative` |
| `bmk:*` | P0 | `bmk:save-passwords`（默认 `false`，书签不写明文密码）, `bmk:auto-sync`（P2） |
| `file:*`, `log:*`, `dns:*` | P1/P2 | `file:charset`, `file:use-fallocate`, `file:use-lock`；`log:enabled`, `log:file`, `log:level`, `log:prefix-*`；`dns:order` |

> 键名差异：`xfer:rate-limit` 在 lftp 中实际为 `net:limit-rate`（moftp 按 SPEC §1.4 对齐规范名，旧键保留为别名）；`cmd:default-protocol` / `cmd:prompt` 对应 lftp 同名键。

---

## 4. 已知偏差与降级

1. **vsftpd TLS session reuse**：S4 使用 pyftpdlib TLS 替代未安装的 vsftpd（`require_ssl_reuse=YES`）。rustls 客户端不为数据连接复用控制通道 TLS session；若部署到启用 `require_ssl_reuse=YES` 的 vsftpd，数据连接可能被拒（`522`/`426`）。pure-ftpd / pyftpdlib TLS / FileZilla Server 无此要求。
2. **S5 隐式 FTPS 端口**：因非 root 运行，隐式 TLS 监听高端口 21005 而非 990；URL 中显式写端口即可。
3. **S6 SFTP 认证**：隔离 sshd 仅启用公钥认证（`PasswordAuthentication no`，无系统测试用户密码）；密码认证/kbd-int 代码路径有单元测试覆盖，但真实服务端密码用例标记 SKIP。
4. **FXP / HTTP / HFTP / FISH / BT / MODE Z / 代理 / Lua**：按 PLAN/SPEC 明确排除，不实现。
5. **输出重定向与管道**：`>` / `|` 为 P2 延期，执行时返回退出码 2 并打印 `pipes and redirections are not supported yet (P2)`。
6. **`-e` / `-E` 语义**：
   - `get/put/mget/mput/pget`：`-e` 删除目标侧已有文件（get 删本地、put 删远端），`-E` 成功后删除源文件；与 lftp 一致。
   - `mirror`：同时支持短写 `-e` 与长选项 `--delete`（删除目标多余文件），以及 `--Remove-source-files`、`--Move`。
7. **编码范围**：`ftp:charset` / `sftp:charset` / `file:charset` / `cmd:encoding` 使用 `encoding_rs` 支持 UTF-8、GBK、Shift_JIS、Big5、EUC-JP、ISO-8859-1 等 WHATWG 编码；非法字节序列 `lossy` 降级不崩溃。Linux `locale`/ICONV 专有名称（如 `GB18030` 之外的系统别名）不在 `encoding_rs` 覆盖范围内。
8. **FTP LIST 非标准格式**：按 `Unknown` 降级，size/mtime 缺失时 mirror 按「无法判断→传输」处理。S2 混合 POSIX/DOS LIST 已通过降级契约测试。
9. **符号链接事实与默认 `ls -a`**：pyftpdlib 的 MLSD 不发出 `type=OS.unix=slink:*`，因此 `ls -l` / `mirror` 将符号链接当作普通文件/目录展开（lftp 在其 Feat 中含 `perm=` 时显示 `l` 类型）。另外 lftp `ls -l` 默认显示 `.hidden`，moftp 默认隐藏点文件（需 `ls -la`）。差分报告的 `ls -l`/`du -ab` 归一化比对仅这部分信息性差异。
10. **suppaftp 下载完成告警**：FTP 读取流到达 EOF 时未调用异步 `finish()`，suppaftp 输出 `WARN transfer stream dropped without finish(); its reply is read by the next command` / `WARN a dropped transfer stream failed: [426]`；下一次控制命令会排空 226 应答，功能与 SHA256 均正确（进度文本/告警属允许差异）。
11. **SFTP 故障注入**：S3 代理仅能注入明文 FTP；SFTP 通道加密，E2 的断点续传通过预置 524288 B 部分本地文件模拟，E3 的 4 通道并发由 SFTP pget 独立 channel 验证。
12. **TEST_FIXTURES.md 场景脚本的两处语法修正**（与真实 lftp 4.9.3 对齐）：
    - E4 中 `--exclude=*.log` 在 lftp 与 moftp 中都是**非法正则**（`repetition operator missing expression`）；应使用 `--exclude-glob=*.log` 或 `--exclude='.*\.log'`。
    - E6 中 `source -e "echo from-source"` 在 lftp 4.9.3 中会执行外部 `echo` 并把 stdout 当脚本再解释（导致 `未知命令 from-source`）；moftp 行为一致，故使用 `source -e "echo echo from-source"`。另 `bookmark add <url>` 默认剔除密码，需配合 `user <u>,<p>` 才能在有密码服务端 `open mysite`。
    - mirror 默认按 size 判定更新（与 lftp 一致），仅 `-n` 时用 mtime；因此 E4 上传覆盖用例中源文件 `stale.txt` 需与目标不同大小。
13. **`pget` 状态文件**：`.lftp-pget-status` 是续传状态（SPEC §5.6/§7），中断后保留，成功合并后删除；`cleanup_temp_files` 仅清理 `.moftp-tmp-*` / `.moftp-part-*` / `.lftp-pget-status.tmp`。
14. **`mirror` 部分选项降级**：`--ascii` 仅设置 `ignore_size`，未做 CRLF 转换；`-O`/`--target-directory`、`--file`、`--directory`、`--skip-noaccess`、`--overwrite`/`--no-overwrite`、`--use-cache` 仅解析接受、不改变行为；`source` 与 `target` 同为远端 URL 时（FXP 或本地中转）返回 `Unsupported`；`--on-change` 通过异步回调交给 CLI 执行（脚本 `--dry-run` 下零副作用），`--loop` 无延迟/重试退避。

---

## 5. 真实服务端验收结果

### 5.1 契约矩阵（`MOFTP_TEST_SERVERS=1 cargo test --test contract`）

| 服务端 | 结果 | 说明 |
|---|---|---|
| S7 LocalFs | PASS | C01–C15（C12 chown/C14 raw_command 按 caps SKIP） |
| S1 FTP | PASS | C12 symlink 按 caps SKIP（`caps.mlsd=true`, `rest_download=true`） |
| S2 降级 FTP | PASS | 能力兼容子集 + APPE 降级；size/mdtm/REST 用例按 caps SKIP |
| S4 显式 FTPS | PASS | `ssl:ca-file` 校验自签证书；C12 SKIP |
| S5 隐式 FTPS | PASS | C12 SKIP |
| S6 SFTP | PASS | C12 chown/C14 raw_command 按 caps SKIP |

### 5.2 E2E 场景（`MOFTP_TEST_SERVERS=1 cargo test --test e2e` / `tests/run_e2e.sh`）

E1–E6 × {S1 FTP, S6 SFTP} = **12/12 PASS**：文件树 SHA256、代理断线后 `REST 524288` 与 `-c` 幂等、pget 4 分块与状态文件续传、mirror 过滤/空目录/幂等/`-R --delete`、作业队列与 `net:connection-limit=2`、`-c`/`-f` 脚本/别名/书签（无明文密码）全部断言通过。

### 5.3 lftp 差分（`MOFTP_DIFF_LFTP=1 tests/diff_vs_lftp.sh`）

同一 S1 服务端、同一数据集，分别执行 `open / ls -l / du -ab / mkdir -p / get / mget / put / mput / pget -n 4 / mirror / mirror --dry-run`：

| 差分维度 | 结果 |
|---|---|
| 文件树 SHA256 清单（类型/权限/大小/哈希/符号链接目标） | **PASS**：36 项完全一致 |
| `mirror --dry-run` 动作集合（新目标） | **PASS**：25 个动作完全一致（归一化 URL 编码、密码、绝对路径与 `chmod -f` 行后） |
| `mirror --dry-run` 动作集合（已同步目标） | **PASS**：双方均为 0 动作 |
| 脚本退出码 | **PASS**：lftp=0, moftp=0 |
| `ls -l` / `du -ab` 归一化输出 | **信息性差异**：仅符号链接事实（见 §4.9）与默认点文件可见性；`du -ab` 全部一致 |

报告位置：`$MOFTP_TEST_ROOT/diff/report.txt`（脚本运行时生成）。

---

## 6. 真实服务端测试中发现并修复的缺陷

| # | 缺陷 | 修复 | 自动化断言 |
|---|---|---|---|
| 1 | CLI 安装交互认证回调时将 `AuthConfig::default()` 的 `discover_default_keys=false` 带入模板，导致 SFTP 从不探测 `~/.ssh/id_*` | `SessionManager::set_interactive_auth` 设置 `discover_default_keys: true` | `crates/moftp-transfer/src/session.rs` 单元测试；E1–E6/S6 |
| 2 | `FtpBackend::list(<file>)` 未拒绝文件（pyftpdlib 返回单行 LIST） | 先用 `SIZE`（或单行启发式）检测并报 `Error::Path` | 契约 C03 全后端 |
| 3 | `FtpBackend::read_range(offset > size)` 对 pyftpdlib 触发 `554 REST position > file size` | `offset >= size` 时直接返回空流 | 契约 C09 全后端 |
| 4 | `FtpBackend::reconnect()` 未恢复原 cwd（新控制连接回到 `/`） | 重连后 `CWD <old_cwd>` 并同步缓存 | 契约 C15 全后端 |
| 5 | `FtpReader::poll_read` 字段 drop 顺序可能先释放控制锁 | 增加 `Drop` 实现，先 drop 数据流后释放控制锁 | 契约 C06–C09 |
| 6 | `get -c` 失败时删除临时文件，无法按 SPEC §5.4 断点续传 | `-c` 且已有部分数据时提交部分文件为目标，供下次 REST 续传 | `crates/moftp-transfer/tests/transfers.rs::get_continue_preserves_partial_after_short_transfer`；E2/S1 |
| 7 | `cleanup_temp_files` 在进程退出时删除 `.lftp-pget-status`，导致 `pget -c` 无法续传 | 保留状态文件，仅删除 `.tmp` 与 part 文件 | `crates/moftp-cli/src/commands/mod.rs` 与 `tests/reliability.rs` 单测；E3/S1 |
| 8 | `lcd` 未同步进程 cwd，导致 `glob`/补全等按旧 cwd 解析 | `lcd`/`lcd -` 同步 `std::env::set_current_dir` | E6/S1、E6/S6 |
| 9 | `FtpBackend::stat("/")` 在 pyftpdlib 上失败，导致 `du -ab` 报 550 | 根目录直接返回 `EntryKind::Dir` | 契约 C04 `stat("/")`；差分测试 `du -ab` |

S1 服务端 fixture 亦做了两处标准化以贴近真实 Unix FTP：`FEAT` 通告 `MLSD` 与 `unix.mode*`，`MLST` 将 pyftpdlib 的 `unix.mode=0o644` 修正为 RFC 3659 的 `unix.mode=0644`（否则 lftp mirror 会创建 000 权限文件）。
