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
| 目录与列表 | P1 | `cls`, `rels`, `nlist`, `renlist` |
| 文件管理 | P0 | `get`, `put`, `mget`, `mput`, `pget`, `mirror`, `upload`, `download` |
| 文件管理 | P1 | `reget`, `reput`, `mv`, `mmv`, `mrm`, `cat`, `zcat`, `more`, `zmore`, `size`, `mdtm`, `chmod`, `ln` |
| 文件管理 | P2 | `chown`（仅 SFTP；FTP 返回 `Unsupported`） |
| 作业与调度 | P0 | `jobs`, `wait`, `kill`, `queue`, `start`, `stop`, `bg`, `fg` |
| 作业与调度 | P1 | `at`, `repeat`（B5：钟点/相对时间/文件 mtime、`-d` 初始延迟、`-c` 次数上限） |
| 脚本与内建 | P0 | `set`, `unset`, `alias`, `unalias`, `command`, `eval`, `source`, `glob`, `echo`, `help`, `version`, `builtins` |
| 脚本与内建 | P1 | 输出重定向 `>` / `>>`、管道 `\|`（A3）；`cat` 在管道中读取 stdin |
| 脚本与内建 | P2 | `sleep`, `history`（REPL 历史持久化）、`cache` |
| 协议调试 | P1 | `quote`, `site`, `debug` |
| **不支持（排除）** | — | `fxp`/`fxpget`/`fxpput`、`hftp`/`http`/`https`、`fish`、`bt`/`seed`/`leech`、`mode z`（压缩）、代理命令、Lua 模块（`lftp` 专有）；两远端 `mirror` 通过本地临时目录中转，**不是 FXP** |

输出重定向与管道（A3）：

- `>` 截断写入、`>>` 追加写入，作用于内建命令、命令组 `( ... )` 与外部命令的 **stdout**；stderr 保持原终端不重定向；目标不可打开时报 `redirection: cannot open` 并返回 1。
- `\|` 自左向右串行执行各阶段，上一阶段 stdout 经有界缓冲 `PipeStdin` 交给下一阶段 stdin（大输出溢写到临时文件并在结束后清理），退出码取最后一段；`cmd:fail-exit` 对最后一段生效。与 lftp/Unix 并发流式 OS 管道不同，**不是实时并发流**；管道阶段中的未知命令名按 `/bin/sh -c` 本地执行。
- 输入重定向 `<` 仍不支持，解析时报 `input redirection '<' is not supported`，退出码 2。

`mirror` 选项矩阵（A4）：支持 `-R`, `-r`/`--recursion`, `-e`/`--delete`, `--delete-excluded`, `--delete-first`, `-c`, `-n`/`--only-newer`, `--only-missing`, `--only-existing`, `--transfer-all`, `--upload-older`, `--ignore-size`, `--ignore-time`, `-L`/`--dereference`, `--no-symlinks`, `-p`/`--no-perms`, `-a`/`--allow-chown --allow-suid --no-umask`, `-P`/`--parallel`, `--use-pget-n`, `--newer-than`, `--older-than`, `--size-range`, `--no-empty-dirs`, `--scan-all-first`, `--depth-first`, `--dry-run`, `--script`, `--log`, `--max-errors`, `--on-change`, `--loop`, `-O`/`--target-directory`, `--file`/`-f`, `--directory`/`-F`, `--skip-noaccess`, `--overwrite`/`--no-overwrite`, `--ascii`, `--use-cache`, `--Remove-source-files`, `--Remove-source-dirs`/`--Move` 及 `-i/-x/-I/-X`/`--include*`/`--exclude*` 过滤规则；残留限制见 §4.16。

启动参数：`-c`, `-f`（含 `-f -`）、`-e`, `-p`, `-u user[,pass]`, `-d`, `--norc`, `--env-password`, `--version`, `--help`, 位置 `site`。`exit [bg|kill|wait]`（B4）与退出码：`0`/`1`/`2`/`130`/`143` 与 SPEC §3 一致。

---

## 3. `set` 变量支持矩阵（`set -a` 共 148 个键）

`Settings` 支持规范键名、大小写不敏感、唯一前缀/后缀缩写（如 `set pas` → `ftp:passive-mode`）、`yes/no/on/off/true/false` 与 `K/M/G` 速率/大小后缀；`set -a` 全量输出、`set -d` 默认值、`unset` 恢复默认。

| 命名空间 | 级别 | 代表键与说明 |
|---|---|---|
| `cmd:*` | P0 | `cmd:prompt`, `cmd:default-protocol`, `cmd:fail-exit`, `cmd:interactive`, `cmd:ls-default`, `cmd:cls-default`, `cmd:cls-completion-default`, `cmd:trace`, `cmd:debug`, `cmd:encoding`, `cmd:history-size`, `cmd:nullglob`, `cmd:time-style`, `cmd:remote-completion`, `cmd:show-status`, `cmd:status-interval`, `cmd:save-rl-history` |
| `cmd:*` | P1 | `cmd:at-background`, `cmd:at-exit`, `cmd:at-exit-bg`, `cmd:at-exit-fg`, `cmd:at-finish`, `cmd:at-queue-finish`, `cmd:at-terminate`（B1.1 全部在退出/作业或队列完成等时机触发，钩子字符串由内建脚本解释器执行，含重入保护） |
| `cmd:*` | P2 | `cmd:verbose`, `cmd:parallel`, `cmd:queue-parallel`, `cmd:verify-host`, `cmd:verify-path`, `cmd:long-running`, `cmd:save-cwd-history`, `cmd:set-term-status`（仅接受/持久化，未接线） |
| `ftp:*` | P0 | `ftp:passive-mode`, `ftp:prefer-epsv`, `ftp:fix-pasv-address`, `ftp:ssl-force`, `ftp:ssl-allow`, `ftp:use-mlsd`, `ftp:use-feat`, `ftp:use-size`, `ftp:use-mdtm`, `ftp:use-site-chmod`, `ftp:use-utf8`, `ftp:use-abor`, `ftp:rest-stor`, `ftp:charset`, `ftp:timezone`, `ftp:anon-user`, `ftp:anon-pass`, `ftp:list-options`（A2：LIST 选项生效，拒绝时自动回退）, `ftp:nop-interval`, `ftp:use-site-idle`（B1.4：长传输期间 `NOOP` / `SITE IDLE <net:idle>` 保活） |
| `ftp:*` | P2 | `ftp:sync-mode`（未接线：控制通道始终逐条同步收发，不实现命令流水线）, `ftp:auto-passive-mode`, `ftp:waiting-150-timeout`, `ftp:abor-max-wait`, `ftp:accept-proxy-env`（仅接受/持久化） |
| `sftp:*` | P0 | `sftp:auto-confirm`（B3：接受并回写未知主机密钥到 `known_hosts`，不能覆盖不匹配/`@revoked` 密钥）, `sftp:charset`, `sftp:size-read`, `sftp:size-write`, `sftp:max-packets-in-flight` |
| `sftp:*` | P2 | `sftp:connect-program`, `sftp:server-program`, `sftp:use-full-path`, `sftp:protocol-version`（公钥认证与 SFTP 版本由内建 russh 实现，不启动外部 `ssh`，协议版本不可覆盖） |
| `ssl:*` | P0 | `ssl:ca-file`, `ssl:verify-certificate`, `ssl:check-hostname`, `ssl:use-sni` |
| `ssl:*` | P2 | `ssl:cert-file`, `ssl:key-file`（客户端证书认证未实现）、`ssl:crl-file`, `ssl:priority` |
| `net:*` | P0 | `net:max-retries`, `net:reconnect-interval-base/multiplier/max`, `net:connection-limit`, `net:timeout`, `net:limit-rate`, `net:limit-total-rate` |
| `net:*` | P1 | `net:limit-max`, `net:limit-total-max`（B1.1 已生效：每会话/全局累计传输字节配额，超限即中止；与 lftp 的未用速率累积上限语义不同，见 §4） |
| `net:*` | P2 | `net:idle`, `net:socket-buffer`, `net:persist-retries`, `net:connection-limit-timer`, `net:dns-order` |
| `xfer:*` | P0 | `xfer:use-temp-file`, `xfer:parallel`, `xfer:timeout`, `xfer:verify`, `xfer:buffer-size`, `xfer:disk-full-fatal`, `xfer:destination-directory` |
| `xfer:*` | P1 | `xfer:clobber`, `xfer:auto-rename`, `xfer:make-backup`, `xfer:keep-backup`, `xfer:backup-suffix`（B1.2 按 lftp 优先级接线，支持 `strftime` 子集后缀与失败回滚；默认值与 lftp 不同，见 §4） |
| `xfer:*` | P2 | `xfer:rate-period`, `xfer:rate-precise`（未接线：令牌桶刷新固定按每次读写，统计周期不可配）, `xfer:temp-file-name`, `xfer:eta-period`（仅接受/持久化） |
| `mirror:*` | P0/P1 | 接受并持久化全部 16 个 `mirror:*` 键；仅 `mirror:parallel`（别名 `mirror:parallel-transfer-count`）, `mirror:use-pget-n`, `mirror:overwrite`, `mirror:skip-noaccess` 由 CLI 映射为选项；`mirror:only-newer`, `mirror:exclude-regex`, `mirror:include-regex`, `mirror:order`, `mirror:set-permissions`, `mirror:require-source`, `mirror:sort-by`, `mirror:delete`, `mirror:dereference`, `mirror:ignore-time`, `mirror:no-empty-dirs`, `mirror:parallel-directories` 仅接受/持久化（选项需显式在命令行给出） |
| `pget:*` | P0 | `pget:default-n`, `pget:min-chunk-size`, `pget:save-status` |
| `cache:*` | P1 | `cache:enable`, `cache:expire`, `cache:cache-empty-listings`（`ls`/`cls` 目录列表缓存；`--use-cache` 可临时开启 mirror 扫描缓存）；`cache:size` 仅用于 `cache` 命令显示/设置而不执行淘汰，`cache:expire-negative` 未接线 |
| `bmk:*` | P0 | `bmk:save-passwords`（默认 `false`，书签不写明文密码）, `bmk:auto-sync`（P2，未接线） |
| `file:*`, `log:*`, `dns:*` | P1/P2 | `file:charset`, `file:use-fallocate`, `file:use-lock`；`log:enabled`, `log:file`, `log:level`, `log:prefix-*`；`dns:order` |

> 键名与默认值差异：`xfer:rate-limit` 在 lftp 中实际为 `net:limit-rate`（moftp 按 SPEC §1.4 对齐规范名，旧键保留为别名）；`cmd:default-protocol` / `cmd:prompt` 对应 lftp 同名键。moftp `xfer:clobber` 默认 `yes`、`xfer:make-backup` 默认 `no`，与 lftp 的 `clobber=no`、`make-backup=yes` 不同（详见 §4）。

---

## 4. 已知偏差与降级

1. **vsftpd TLS session reuse（用户确认不要求支持）**：S4 使用 pyftpdlib TLS 替代未安装的 vsftpd（`require_ssl_reuse=YES`）。rustls 客户端不为数据连接复用控制通道 TLS session；若部署到启用 `require_ssl_reuse=YES` 的 vsftpd，数据连接可能被拒（`522`/`426`）。用户已确认不要求支持该配置；pure-ftpd / pyftpdlib TLS / FileZilla Server 无此要求。
2. **S5 隐式 FTPS 端口（测试环境限制）**：因非 root 运行，隐式 TLS 监听高端口 21005 而非 990；URL 中显式写端口即可。
3. **S6 SFTP 认证（测试环境限制）**：隔离 sshd 仅启用公钥认证（`PasswordAuthentication no`，无系统测试用户密码）；密码认证/kbd-int 代码路径有单元测试覆盖，但真实服务端密码用例标记 SKIP。
4. **FXP / HTTP / HFTP / FISH / BT / MODE Z / 代理 / Lua**：按 PLAN/SPEC 明确排除，不实现；其中两远端 `mirror` 经本地临时目录中转（A4/E7），**不是 FXP**。
5. **输入重定向 `<` 与管道流式差异（A3）**：`>` / `>>` / `|` 已支持，仅 `<` 未支持（解析错误，退出码 2）。重定向仅改 stdout、stderr 保持原终端；管道为阶段串行缓冲（`PipeStdin`，大输出溢写临时文件）而非并发流式 OS 管道，退出码取最后一段；未知命令名作为本地 `/bin/sh -c` 执行。
6. **编码范围**：`ftp:charset` / `sftp:charset` / `file:charset` / `cmd:encoding` 使用 `encoding_rs` 支持 UTF-8、GBK、Shift_JIS、Big5、EUC-JP、ISO-8859-1 等 WHATWG 编码；非法字节序列 `lossy` 降级不崩溃。Linux `locale`/ICONV 专有名称（如 `GB18030` 之外的系统别名）不在 `encoding_rs` 覆盖范围内。
7. **FTP LIST 非标准格式**：按 `Unknown` 降级，size/mtime 缺失时 mirror 按「无法判断→传输」处理。S2 混合 POSIX/DOS LIST 已通过降级契约测试；MLSD 缺少符号链接事实时，A5 通过补充 `LIST -la` 解析按名称合并 `->` 链接信息，默认 `ls` 显示点文件、`-A`/`--almost-all` 隐藏点文件（已消除旧的 `ls -l`/`du` 归一化差异）。
8. **SFTP 故障注入（测试环境限制）**：S3 代理仅能注入明文 FTP；SFTP 通道加密，E2 的断点续传通过预置 524288 B 部分本地文件模拟，E3 的 4 通道并发由 SFTP pget 独立 channel 验证。
9. **`pget` 状态文件**：`.lftp-pget-status` 是续传状态（SPEC §5.6/§7），中断后保留，成功合并后删除；`cleanup_temp_files` 仅清理 `.moftp-tmp-*` / `.moftp-part-*` / `.lftp-pget-status.tmp`。
10. **`xfer:clobber` / `xfer:make-backup` 默认值与 lftp 不同（B1.2）**：moftp 默认 `xfer:clobber=yes`、`xfer:make-backup=no`（保持既有覆盖行为）；lftp 默认 `xfer:clobber=no`、`xfer:make-backup=yes`。覆盖保护、自动改名（`xfer:auto-rename`）、备份与失败回滚逻辑均已按 lftp 优先级接线，但依赖默认值时需显式 `set`。
11. **`net:limit-max` / `net:limit-total-max` 语义差异（B1.1）**：moftp 将其实现为每会话/全局的**累计传输字节配额**，超出即中止并报错；lftp 中是 `net:limit-rate` / `net:limit-total-rate` 的「未用速率累积（令牌桶突发）」上限，`0` 表示 `2 × limit-rate`。另外 `net:limit-rate` 仅支持单一速率值，不支持 lftp 的 `down:up` 冒号分别限速。
12. **`exit bg` 未 fork/setsid（B4）**：`exit bg` 在当前进程内保留后台作业与队列（由监视任务等待其结束后 `std::process::exit`），不创建独立会话/守护进程，终端挂断与 SIGHUP 行为与 lftp 不同；非 kill 退出会自动启动停止的队列并等待排空，`exit kill` 立即取消作业且不启动停止队列。`cmd:at-*` 钩子及 `at`/`repeat` 作业由内建脚本解释器执行（非外部 shell 后台进程），含重入保护；`at` 过去时间立即执行，`repeat` 不支持 cron 表达式。
13. **`ssh_config` 未支持项（B2）**：仅解析 `Host`、`HostName`、`User`、`Port`、`IdentityFile`、`IdentitiesOnly`、`PreferredAuthentications`、`PubkeyAuthentication`、`PasswordAuthentication`、`Include`（递归深度上限 8）、`UserKnownHostsFile`、`StrictHostKeyChecking`，支持 `%d`/`%h`/`%r`/`%u`/`%%` 标记及「首个获得值生效」规则；`Match` 块、`ProxyJump`/`ProxyCommand`、`ForwardAgent`、`ControlMaster`、`HostKeyAlgorithms` 等未实现，未知指令静默跳过。
14. **`StrictHostKeyChecking=ask` 不交互（B5）**：仅将 `no`/`off`/`accept-new` 映射为自动确认，其余值（含 `ask`、`yes`）均走严格非交互校验，不弹出终端确认提示。`sftp:auto-confirm=yes` 会接受并回写**未知**主机密钥到 `known_hosts`，但绝不覆盖不匹配或 `@revoked` 密钥。
15. **仅接受/持久化、未改变行为的变量**：`ftp:sync-mode`（控制通道始终逐条同步收发，不实现命令流水线）、`xfer:rate-period` / `xfer:rate-precise`（令牌桶固定按每次读写刷新，统计周期不可配）、`ftp:auto-passive-mode`、`ftp:waiting-150-timeout`、`ftp:abor-max-wait`、`ftp:accept-proxy-env`、`xfer:eta-period`、`xfer:temp-file-name`、`sftp:protocol-version`、`cmd:verbose` / `cmd:parallel` / `cmd:queue-parallel` / `cmd:verify-host` / `cmd:verify-path` / `cmd:long-running` / `cmd:save-cwd-history` / `cmd:set-term-status`、`bmk:auto-sync`、`mirror:only-newer` / `mirror:sort-by` / `mirror:delete` 等 `mirror:*` 默认值、`cache:size`（不淘汰）/ `cache:expire-negative` 等。
16. **`mirror` 残留限制（A4 后）**：`--loop` 无延迟/重试退避（最多 1024 轮）；`--use-cache` 仅在单次 mirror 扫描内复用目录列表（每轮开始清空缓存，不跨命令持久化）；`--on-change` 由 CLI 通过内建脚本解释器执行（`--dry-run`/`--script` 下零副作用）；源与目标同为远端 URL 时经本地临时中转（非 FXP），中转目录在成功/失败/取消后清理。
17. **TEST_FIXTURES.md 场景脚本的注意事项**（与真实 lftp 4.9.3 对齐）：
    - E4 中 `--exclude=*.log` 在 lftp 与 moftp 中都是**非法正则**（`repetition operator missing expression`）；应使用 `--exclude-glob=*.log` 或 `--exclude='.*\.log'`。
    - E6 中 `source -e "echo from-source"` 在 lftp 4.9.3 中会执行外部 `echo` 并把 stdout 当脚本再解释（导致 `未知命令 from-source`）；moftp 行为一致，故使用 `source -e "echo echo from-source"`。另 `bookmark add <url>` 默认剔除密码，需配合 `user <u>,<p>` 才能在有密码服务端 `open mysite`。
    - mirror 默认按 size 判定更新（与 lftp 一致），仅 `-n` 时用 mtime；因此 E4 上传覆盖用例中源文件 `stale.txt` 需与目标不同大小。

---

## 5. 真实服务端验收结果

以下为当前工作树实测数字：`cargo test --workspace` = **452/452 PASS**；`MOFTP_TEST_SERVERS=1 tests/run_e2e.sh` = 契约 **6/6 PASS** + E2E **15/15 PASS**；`MOFTP_DIFF_LFTP=1 tests/diff_vs_lftp.sh` 全项 PASS。

### 5.1 契约矩阵（`MOFTP_TEST_SERVERS=1 cargo test --test contract`，6/6 PASS）

| 服务端 | 结果 | 说明 |
|---|---|---|
| S7 LocalFs | PASS | C01–C15（C12 chown/C14 raw_command 按 caps SKIP） |
| S1 FTP | PASS | C12 symlink 按 caps SKIP（`caps.mlsd=true`, `rest_download=true`） |
| S2 降级 FTP | PASS | 能力兼容子集 + APPE 降级；size/mdtm/REST 用例按 caps SKIP |
| S4 显式 FTPS | PASS | `ssl:ca-file` 校验自签证书；C12 SKIP |
| S5 隐式 FTPS | PASS | C12 SKIP |
| S6 SFTP | PASS | C12 chown/C14 raw_command 按 caps SKIP |

### 5.2 E2E 场景（`MOFTP_TEST_SERVERS=1 cargo test --test e2e` / `tests/run_e2e.sh`，15/15 PASS）

E1–E6 × {S1 FTP, S6 SFTP} 加 E7/S1→S6 两远端中转，以及 A1/A2 真实服务端检查（默认 `ls -l` 点文件、无 426/dropped-stream 告警、`ftp:list-options -a`）、B2/B3 真实 sshd 检查（`SSH_CONFIG` 别名、`sftp:auto-confirm` 学习 `known_hosts`）全部断言通过：文件树 SHA256、代理断线后 `REST 524288` 与 `-c` 幂等、pget 4 分块与状态文件续传、mirror 过滤/空目录/幂等/`-R --delete`/`-L`/`--use-cache`、作业队列与 `net:connection-limit=2`、`-c`/`-f` 脚本/别名/书签（无明文密码）、两远端经本地中转（无残留中转目录）。

### 5.3 lftp 差分（`MOFTP_DIFF_LFTP=1 tests/diff_vs_lftp.sh`）

同一 S1 服务端、同一数据集，分别执行 `open / ls -l / du -a / mkdir -p / get / mget / put / mput / pget -n 4 / mirror -L / mirror -L --dry-run`：

| 差分维度 | 结果 |
|---|---|
| 文件树 SHA256 清单（类型/权限/大小/哈希/符号链接目标） | **PASS**：36 项完全一致 |
| `mirror --dry-run` 动作集合（新目标） | **PASS**：25 个动作完全一致（归一化 URL 编码、密码、绝对路径与 `chmod -f` 行后） |
| `mirror --dry-run` 动作集合（已同步目标） | **PASS**：双方均为 0 动作 |
| 脚本退出码 | **PASS**：lftp=0, moftp=0 |
| `ls -l` / `du -a` 归一化输出 | **PASS**：完全一致（A2/A5 消除了符号链接事实与默认点文件可见性差异） |
| moftp stderr | **PASS**：无 `WARN transfer stream dropped` / `[426]` 告警（A1 修复，无需过滤） |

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
