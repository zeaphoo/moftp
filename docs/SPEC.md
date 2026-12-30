# moftp 行为规格（SPEC）

> 与 [`PLAN.md`](PLAN.md) 的 WBS 一一对应。未明确说明时以 lftp 4.8.1 行为为准。

---

## 1. `RemoteFs` 契约

### 1.1 方法语义与错误码

| 方法 | 语义 | 成功条件 | 失败映射 |
|---|---|---|---|
| `pwd()` | 返回规范化的当前远程绝对路径（`/` 根） | 服务器返回 257 / SFTP canonicalize | `NotConnected` / `Remote` |
| `cwd(path)` | 支持绝对/相对/`~`/`..`；成功后更新缓存 cwd，压入会话历史栈 | 目标存在且为目录 | `Path`（非目录/不存在） |
| `cdup()` | 等价于 `cwd("..")` | 非根目录时成功 | 根目录下报错 `Path("/")` |
| `list(None)` / `list(Some(p))` | 返回排序后的 `Vec<Entry>`；不含 `.`/`..`；`Entry.path` 为完整远程路径 | 目录可读 | 路径为文件时报错 |
| `stat(path)` | `MLST`/`lstat`；失败则降级 `SIZE`+`MDTM` | 目标存在 | `Remote(550)` / `Path` |
| `mkdir(path, parents)` | `parents=true` 时逐级创建；目录已存在且 `mkdir -f` 时忽略 | 目录存在 | 已存在且非 `-f` → `Remote` |
| `rmdir(path)` | 仅删空目录 | 目录为空 | 非空 → `Remote` |
| `remove(path)` | 删文件；`rm -r` 由命令层递归调用 | 目标删除 | 目录需 `rmdir`/`rm -r` |
| `rename(from,to)` | 原子重命名 | 成功 | 目标已存在/跨设备 → `Remote` |
| `chmod(path,mode)` | `mode` 为 unix 权限位；FTP 经 `SITE CHMOD`，SFTP 用 setstat | 服务器接受 | `Unsupported` |
| `chown(path,uid,gid)` | SFTP setstat；FTP 返回 `Unsupported` | 成功 | `Unsupported` |
| `symlink(target,link)` | FTP 尝试 `SITE SYMLINK`，SFTP `symlink` | 成功 | `Unsupported` |
| `readlink(path)` | SFTP `readlink`；FTP 返回 `Unsupported` | 成功 | `Unsupported` |
| `size(path)` | 文件字节数（目录返回错误） | 数字响应 | `Remote` |
| `mdtm(path)` | UTC 修改时间；不支持返回 `Ok(None)` | 成功或能力缺失 | 不得因能力缺失报错 |
| `read_range(path,offset,limit)` | 从 `offset` 开始读，最多 `limit` 字节；`offset > size` 返回空流 | 数据流建立 | `Unsupported`（无 REST 且 offset>0 时由调用方降级） |
| `write_from(path,offset,reader)` | `offset==0` 截断写入；`offset>0` 从该位置续写，返回**本次**写入字节数 | 传输完成且服务器确认 | 部分写失败需由调用方清理 |
| `raw_command(cmd)` | FTP `QUOTE`/`SITE`；SFTP 不支持 | 返回完整多行响应 | `Unsupported` |
| `noop()` | 保活；FTP `NOOP` | 连接存活 | `NotConnected` |
| `close()` | 幂等关闭连接 | — | — |
| `reconnect()` | 原地重建底层会话，保留同一 `Arc` 身份 | 新会话认证成功 | `Connect` |

### 1.2 `Caps` 与降级

```
mlsd           → 用 MLSD 解析目录，否则 LIST（POSIX/DOS/fallback）
rest_download  → reget/pget 可发 REST；否则从头重传
rest_upload    → reput 用 REST+STOR；否则用 APPE
append         → APPE 可用
size / mdtm    → mirror 差异判据可用；缺失时按 "无法判断→传输" 处理
chmod/chown    → mirror -a/-p 与 chmod/chown 命令是否尝试
parallel       → pget 允许多连接
raw_command    → quote/site 命令是否可用
```

`Caps` 由 FEAT（FTP）或固定能力集（SFTP/LocalFs）在连接建立时填充，之后只读。

---

## 2. 脚本语法与词法

### 2.1 EBNF

```ebnf
script      := (line | newline)* ;
line        := pipeline ( (';' | '&&' | '||' | '&') pipeline )* [ '&' ] ;
pipeline    := group ( '|' group )* ;                      (* P2 *)
group       := '(' script ')' | simple_cmd ;
simple_cmd  := word ( whitespace word )* ;
word        := unquoted | single_quoted | double_quoted | escaped ;
unquoted    := [^ \t\r\n;'&|()<>#]+ ;
single_quoted := "'" [^']* "'" ;
double_quoted := '"' ( [^"\\] | '\\' any )* '"' ;
escaped     := '\' any ;
comment     := '#' [^\n]* ;                                (* 仅行首或空白后 *)
```

- `&` 紧跟一条命令或 `(...)` 时表示后台执行；单独 `&&` 为逻辑与。
- `\` 在双引号内仅转义 `"`、`\`、`$`、`\n`；在词外转义任意字符。
- 变量替换 `$VAR` / `${VAR}`：仅支持由 `set` 定义的字符串变量与少数内置（`HOME`, `USER`, `LFTP_VERSION`），未定义替换为空串（P2）。
- 词法错误（未闭合引号、非法 `&`）报解析错误，退出码 2，停止当前脚本。

### 2.2 AST 与执行规则

```rust
pub enum Node {
    Simple { argv: Vec<String>, bg: bool },
    Group(Box<Script>),
    Seq(Vec<Node>),
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
    Background(Box<Node>),
    Pipe(Vec<Node>), // P2
}
```

| 节点 | 执行规则 |
|---|---|
| `Seq` | 顺序执行；每条命令更新 `last_exit_code`，不因非零中断 |
| `And(a,b)` | 执行 `a`，仅当 `a.exit==0` 执行 `b` |
| `Or(a,b)` | 执行 `a`，仅当 `a.exit!=0` 执行 `b` |
| `Background(n)` | 提交给 JobManager，立即返回 `exit=0` 与 job id |
| `Pipe` (P2) | 将左侧 stdout 接到右侧 stdin，退出码为最后一段 |

### 2.3 命令别名与缩写

- `alias name value` 存储词序列；展开时只替换首个词，递归深度上限 16，超出报 `alias loop`。
- `command <cmd>` 跳过别名解析。
- 命令名唯一前缀缩写：输入 `mir` → `mirror`；匹配多个（如 `m` → `mget/mput/mirror/mrm/mmv/mdtm`）报 `ambiguous command`。
- 内建优先于同名外部命令；`!` 与 `local` 直接调用 `/bin/sh -c`。

---

## 3. 启动参数与退出码

| 参数 | 行为 |
|---|---|
| `-c <commands>` | 执行字符串后退出，等价于 `-f` 传字符串 |
| `-f <file>` | 执行脚本文件；`-f -` 从 stdin 读取 |
| `-e <cmd>` | 进入交互前先执行一条命令（可与 `site` 同用） |
| `-p <port>` | 覆盖 `open site` 的端口 |
| `-u <user[,pass]>` | 覆盖用户名与密码（逗号或冒号分隔） |
| `-d` | 启动 `debug 3` |
| `--norc` | 不加载 rc 文件 |
| `<site>` | 位置参数，启动时执行 `open <site>`；`default-protocol` 决定裸主机名协议 |
| `--version`, `--help` | 输出版本/帮助并退出 0 |

**退出码**：

| 码 | 含义 |
|---|---|
| 0 | 所有命令成功 |
| 1 | 最后一条命令执行失败（网络/权限/文件不存在） |
| 2 | 命令行或脚本解析错误、未知/歧义命令 |
| 130 | SIGINT 中止 |
| 143 | SIGTERM 中止 |

`-c`/`-f` 模式下：解析错误立即退出 2；命令错误更新 `last_exit_code` 并继续执行后续语句（除非 `cmd:fail-exit=true` 时立即退出 1），最终返回 `last_exit_code`。

---

## 4. 输出格式规范

### 4.1 `ls -l` / `cls -l`

```
drwxr-xr-x   2 user group     4096 2026-12-29 12:34 dirname
-rw-r--r--   1 user group   1048576 2026-12-29 12:35 file name.txt
lrwxrwxrwx   1 user group       12 2026-12-29 12:35 link -> target
```

- 列宽与对齐按 lftp：权限 10 字符 + 空格 + linkcount + owner + group + size（右对齐 8）+ 时间 + 名称。
- `--time-style`：默认 `long-iso`（`YYYY-MM-DD HH:MM`），支持 `iso`、`full-iso`、`+%F` strftime 子集。
- `-F` 追加 `/`（目录）、`@`（符号链接）、`*`（可执行）、`|`（FIFO）；`-h` 人类可读大小（1024 进制，`--si` 1000 进制）。
- `-a` 包含点文件；`cls -1` 单列；`-B` 仅 basename；`-d` 列目录本身；`-S`/`--sort=size|date|name` 排序，`-I` 大小写不敏感排序，`-D` 目录优先。

### 4.2 `du` / `find` / `jobs` / `queue` / `set` / `help`

```
du:   "<size>\t<path>"；-h 人类可读；-c 末尾追加 "total\t<n>"；-d N 限制深度
find: 每行一个完整远程路径；-l 使用 ls -l 格式
jobs: "[1] <state> <command>  <bytes>/<total> (<rate>/s, ETA)"
      state ∈ Running|Queued|Done|Failed|Stopped
queue: "queue for <url>: <n> items" + 每行 "[idx] <command>"
set:  "set <key> <value>"（set -a 全量；set -d 仅默认值；set <key> 单条）
help: "<cmd> - <one line description>"；help <cmd> 输出用法与选项
```

### 4.3 进度与静默规则

- `ProgressSink` 仅对交互 TTY 或显式 `cmd:show-status=true` 输出；`-c`/`-f`/管道 stdout 时静默。
- 进度行格式：`<name>: <done>/<total> (<pct>%) <rate>/s eta <HH:MM:SS>`，每 200ms 或每 64KiB 刷新一次。
- `cmd:trace=true` 时每执行一条命令向 stderr 打印 `+ <expanded command>`。

---

## 5. 路径与传输判定表

### 5.1 远程路径规范化

| 输入 | base=`/a/b` 的结果 |
|---|---|
| `""` / `.` | `/a/b` |
| `c/d` | `/a/b/c/d` |
| `../c` | `/a/c` |
| `/x` | `/x` |
| `~/x` | `~/x`（由后端展开为 home 相对路径） |

FTP `CWD`/`MLSD` 失败时的回退顺序：
1. 去掉尾部 `/`（根除外）重试；
2. 若为绝对路径失败，改为 `CWD <dir>` + `MLSD/LIST ""` + 恢复原 cwd；
3. 仍失败则报错（不静默列错目录）。

### 5.2 FTP 数据通道与超时

- 被动模式命令顺序：`EPSV`（`ftp:prefer-epsv=true`）→ 失败 `PASV`；`ftp:prefer-epsv=false` 直接使用 `PASV`。
- PASV 返回的 IP 与控制连接对端不一致时：`ftp:fix-pasv-address=true` 回连控制连接主机，否则拒绝（防 FTP bounce）。
- 主动模式：`EPRT`（IPv6/IPv4）→ `PORT`；监听超时 `connect:timeout`。
- `read_range`/`write_from` 的数据传输空闲超过 `xfer:timeout`（或 `net:timeout`）时发送 `ABOR`（`ftp:use-abor=true`）、销毁 `TransferStream`、标记可重试错误。

### 5.3 SFTP 认证决策树

```
1. 若 URL 无用户名 → 取 $USER
2. 若提供了 identity 文件（~/.ssh/config 或参数） → 尝试 publickey（含口令提示）
3. 若 SSH_AUTH_SOCK 可用 → 列出 agent 身份，逐个尝试 publickey_with
4. 若提供了密码（URL/-u/--env-password/交互提示） → authenticate_password
5. 若 none 认证成功 → 通过
6. 支持 keyboard-interactive（单次提示）
7. 全部失败 → Error::Auth（不放行连接）
```

主机密钥：默认校验 `~/.ssh/known_hosts`（`HostKeyAlgorithms` 兼容 ssh-ed25519 / ecdsa / rsa-sha2-*）；不匹配 → 拒绝；`sftp:auto-confirm=true` 或 `ssl:verify-certificate=false` 时可跳过并记录警告。

### 5.4 `get` / `get1` / `reget` 判定表

记 `R = remote size`（`caps.size=false` 时 `R = None`），`L = local size`（本地不存在时 `L = 0`），`offset = min(L, R)`。

| `caps.rest_download` | `L` vs `R` | 动作 |
|---|---|---|
| true | `0 < L < R` | 从 `offset` 读远端，以追加方式写本地临时/目标文件；发 `REST L` 或 SFTP `seek(L)` |
| true | `L == R` | 输出 `already downloaded`，0 字节传输，成功 |
| true | `L > R` | 报错 `local file is larger than remote`，不覆盖（除非 `-e`） |
| true | `L == 0` | 全量下载，临时文件 + 原子 rename |
| false | `0 < L < R` | 若 `net:max-retries > 0` 警告并从头覆盖重试；否则报 `REST not supported` |
| 任意 | `R = None` | 全量下载，结束后无法做 size 校验（提示） |

- `-e`：下载前删除本地目标；`-E`：成功后删除远端源文件（校验通过后才执行）。
- `--source-region=from-to`：只传输 `[from, to)` 区间；`--target-position=pos`：写入本地目标的 `pos` 位置（不做原子替换）。
- `-a`：ASCII 模式（CRLF 转换，仅 P2 差异；二进制为默认）。

### 5.5 `put` / `reput` 判定表

记 `L = local size`，`R = remote size`（远端不存在时 `R = 0`）。

| `caps.rest_upload \|\| caps.append` | `R` vs `L` | 动作 |
|---|---|---|
| 支持 | `0 < R < L` | 从本地 `offset=R` 读取，远端 `REST R + STOR`（`rest_upload`）或 `APPE` |
| 支持 | `R == L` | 输出 `already uploaded`，0 字节传输 |
| 支持 | `R > L` | 报错 `remote file is larger than local`，不破坏远端 |
| 支持 | `R == 0` | 全量上传 |
| 不支持 | `0 < R < L` | 报错 `resume not supported` |
| 任意 | `-c` 未指定且 `R>0` | 默认覆盖（`STOR`/`TRUNCATE`） |

上传后调用 `size` 校验，不匹配视为失败并按重试策略重做。

### 5.6 `pget` 分块与状态文件

- 分块数：`n = min(requested_n, max(1, remote_size / pget:min-chunk-size))`；默认 `requested_n = pget:default-n`（默认 5）。
- 分块 `i`（`0..n`）：`start_i = floor(i * size / n)`，`end_i = floor((i+1) * size / n)`，`len_i = end_i - start_i`。
- 状态文件 `<local>.lftp-pget-status`（纯文本）：
  ```
  lftp-pget-status 1
  size <remote_size>
  nchunks <n>
  chunk <i> <done_bytes>
  ...
  ```
  每个分块完成时原子更新（写 `.tmp` + rename）。
- 执行：每分块一条**独立登录连接**（FTP）或独立 SFTP channel（SFTP），`read_range(start_i + done_bytes, len_i - done_bytes)` → 写 `<local>.moftp-part-<i>`。
- 合并：所有分块完成后按序写入 `<local>.moftp-tmp-<pid>-<seq>`，校验总大小（可选 SHA256），原子 rename 为 `<local>`，删除状态文件与分块文件。
- `-c` 无状态文件时按 lftp 行为报错；状态文件大小与远端不符时丢弃状态从头开始。
- 降级：`!caps.parallel || !caps.rest_download` → 单连接全量下载并输出警告。

### 5.7 `mirror` 选项与组合规则

- 参数形式：`mirror [OPTS] [source [target]]`；`upload` = `mirror -R`，`download` = `mirror`。
- 目标推导：
  | 情况 | 结果 |
  |---|---|
  | 两个参数都省略 | local cwd ↔ remote cwd |
  | 省略 target | target = `basename(source)`（相对于对侧 cwd） |
  | target 以 `/` 结尾且非根 | target = `target + basename(source)` |
  | source/target 为 URL | 使用该 URL 的会话（支持 `file://` 与两个不同远程会话） |
- 互斥/冲突：
  - `--only-newer` 与 `-c` 不可同时用（与 lftp 一致，报错）；
  - `--recursion=missing|newer` 与 `--scan-all-first`/`--depth-first`/`--no-empty-dirs` 互斥；
  - `--delete-excluded` 隐含 `--delete`；`--Move` = `--Remove-source-dirs`；`--no-empty-dirs` 隐含 `--depth-first`；`-a` = `--allow-chown --allow-suid --no-umask`。
- `--newer-than` / `--older-than` 参数：可为本地文件路径（取该文件 mtime）或时间表达式（`now-7days`、`yesterday`、`2026-01-01`）。
- `--size-range=RANGE`：`100K-1M`、`-500K`（上限）、`1M-`（下限）。

### 5.8 mirror 过滤引擎

`Vec<FilterRule>` 按命令行出现顺序保存，每条 `{ kind: Include|Exclude, matcher: Regex|Glob, pattern: String }`。

判定函数：
```
result = NoMatch
for rule in filters:
    text = if entry.is_dir { entry.path + "/" } else { entry.path }
    if rule.matches(text):
        result = (rule.kind == Include) ? Include : Exclude
return result
```
- 初始 `NoMatch` 视为 Include（与 lftp 一致：只有被 exclude 且之后无 include 覆盖才排除）。
- `-*-from=FILE` 在解析阶段展开为多条规则，顺序与文件行序一致；忽略空行与 `#` 开头行。
- 正则用 `regex::Regex`（`RegexBuilder::case_insensitive(false)`），glob 用 `globset::Glob`。
- 目录被排除时不递归进入；`-e --delete-excluded` 时目标侧匹配排除的文件/目录会被删除。

### 5.9 mirror 差异判定表

源侧条目 `S`，目标侧对应条目 `T`（不存在时 `T = None`），`reverse = -R`。
默认（无特殊选项）：`size` 不同则传输；`mtime` 仅在 `-n` 时使用。

| 条件 | 默认 | `-n/--only-newer` | `--only-missing` | `--only-existing` | `--transfer-all` |
|---|---|---|---|---|---|
| `T = None` | 传输+建目录 | 传输 | 传输 | 跳过 | 传输 |
| `S.size != T.size` | 传输（源覆盖目标） | 仅当 `S.mtime > T.mtime` | 跳过 | 传（若存在） | 传输 |
| `S.size == T.size` | 跳过 | 仅当 `S.mtime > T.mtime` | 跳过 | 传（若存在） | 传输 |
| `reverse` 且 `T.mtime > S.mtime` | 跳过（保护远端较新文件，`--upload-older` 可覆盖） | — | — | — | 传输 |

补充规则：
- `--ignore-size`：忽略 size 比较；`--ignore-time`：忽略时间（等同默认仅 size）。
- `mtime` 精度：FTP `MDTM` 秒级、`MLSD modify` 秒级、SFTP 纳秒级；比较时统一截断到秒，避免误判；`ftp:timezone` 影响 POSIX LIST 时间解析。
- 符号链接：默认镜像创建符号链接（`-p` 不影响）；`--no-symlinks` 跳过；`-L/--dereference` 按文件传输其内容；`mirror -R` 遇符号链接默认跳过（与 lftp 一致，FTP 无法建链接），`-RL` 上传指向内容。
- `--delete`：目标侧存在而源侧不存在的文件/目录被删除；`--delete-excluded`：连被排除的也删；`--delete-first`：删除动作先于传输。
- `--no-empty-dirs`：只创建含待传文件的目录。
- 权限：`-p/--no-perms` 不设置权限；`-a` 尝试 chown/suid 并忽略 umask。

`TransferPlan` 结构确保 `--dry-run`/`--script` 与实际执行共用同一计划：
```
create_dirs: Vec<PlanDir>       # mkdir -p <path>
transfers:   Vec<PlanTransfer>  # source, target, size, resume
deletes:     Vec<String>        # rm -r <path>
symlinks:    Vec<PlanSymlink>   # ln -s <target> <link>
```

### 5.10 `du` / `find`

- `du` 递归统计子目录总大小；`-S` 不含子目录；`-d N` 限制深度（0 = summarize）；`-a` 输出每个文件；`--exclude=PAT` 用 glob 匹配路径。
- `find [OPTS] [dir...]` 默认从当前远程目录递归，深度 `-d N`，`-l` 长格式；输出排序稳定（按路径字典序）。

---

## 6. 作业与队列状态机

### 6.1 Job 生命周期

```
                 submit
                   │
                   ▼
              ┌─────────┐  start (队列调度)  ┌─────────┐
              │ Queued  │ ─────────────────► │ Running │
              └─────────┘                    └────┬────┘
                   │ cancel                       │ cancel / error / complete
                   ▼                              ▼
              ┌─────────┐                 ┌───────────────────┐
              │ Stopped │◄────────────────│ Done|Failed|Stopped│
              └─────────┘                 └───────────────────┘
```

- `CancellationToken` 由 `tokio::sync::watch::channel(false)` 实现；传输循环每次读取 64KiB 后检查 token。
- `kill` 先置 token，再等待 `JoinHandle`（最多 3s），超时则强制 abort；无论如何都要清理临时文件与子任务。
- `wait` 无参数等待所有非 Stopped 作业；带 id 等待指定作业并返回其退出码。

### 6.2 队列语义

- 每个 `ConnectionUrl::key()` 一个 `VecDeque<QueuedCommand>` 与一个 worker；`queue <cmd>` 捕获**提交时**的会话与 cwd。
- `queue stop`：停止取新项，当前运行项继续；`queue start`：恢复；`queue` 无参：打印状态（若队列不存在则创建空停止队列）。
- `queue -n idx <cmd>` 插入到 idx 前；`-d [idx|glob]` 删除；`-m <idx|glob> [dest]` 移动（dest 省略则移到末尾）。
- `start [label]` / `stop [label]` 为 queue start/stop 的别名。

### 6.3 并发与限流

- 两层信号量：`net:connection-limit` 限制全局协议连接/ worker 数；`xfer:parallel` 与 `mirror -P N` / `get -P N` 限制单命令内文件并行数。
- `RateLimiter` 全局单例，读取 `net:limit-rate`（每连接）与 `net:limit-total-rate`（全局合计）；`set` 修改立即生效。
- `at <time> -- <cmd>` 与 `repeat` 产生的作业受同一 JobManager 管理，可被 `jobs`/`kill` 看到。

---

## 7. 配置、状态文件与持久化

| 路径 | 内容 | 受控变量 |
|---|---|---|
| `/etc/moftp.conf`, `~/.moftrc`, `${XDG_CONFIG_HOME:-~/.config}/moftp/rc` | 启动 `set`/`alias`/`bookmark` 脚本 | `--norc` |
| `${XDG_DATA_HOME:-~/.local/share}/moftp/history` | rustyline 历史 | `cmd:history-size`, `cmd:save-rl-history` |
| `${XDG_DATA_HOME:-~/.local/share}/moftp/bookmarks` | `name\turl` 每行一条 | `bmk:save-passwords`（默认 false，保存时剔除 password） |
| `${XDG_STATE_HOME:-~/.local/share}/moftp/cwd` | 每站点上次 cwd | `cmd:save-cwd-history` |
| `<local>.lftp-pget-status` | pget 分块进度 | — |
| `.moftp-tmp-<pid>-<seq>` / `.moftp-part-<id>-<i>` | 传输临时文件（退出/失败必清理） | `xfer:use-temp-file` |

`bm:<name>/path` 解析：查书签 `<name>` 得到基础 URL，将 `/path` 追加到其 path 后；未找到书签报错。

---

## 8. 安全边界与错误处理

| 风险 | 处理 |
|---|---|
| FTP `QUOTE` 命令注入 | suppaftp `custom_command` 拒绝含 `\r`/`\n` 的命令；`site` 同样过滤 |
| 路径穿越 | 本地目标路径经 `normalize` 后不得越过 `lcd` 根目录之外（`-O` 显式绝对路径除外）；远程 `..` 按 POSIX 规范化 |
| 符号链接环 | mirror 扫描维护 `(dev, ino)` 或规范化路径集合检测环，遇环报错跳过 |
| TLS 证书校验 | 默认 `ssl:verify-certificate=true`；仅显式关闭或 `sftp:auto-confirm` 时跳过，并输出警告 |
| 密码泄露 | `debug`/日志/`pwd -p` 以外所有输出对密码脱敏；`bookmark` 默认不存密码；`ps` 可见的 `-u pass` 无法避免，文档提示改用环境变量/交互提示 |
| 磁盘满 | 写入失败立即中止，清理临时文件，返回可重试错误；`xfer:disk-full-fatal=true` 时直接失败 |
| 大文件 | 所有 offset/size 使用 `u64`；FTP `REST` 使用 64 位传输，禁止 `usize` 截断（32 位平台） |
| 非法编码 | 文件名解码用 `String::from_utf8_lossy` 或 `encoding_rs` 指定编码，不得 panic |

**错误分类**：
- `retryable`: `Timeout`, `Connect`, `Io(ConnectionReset|BrokenPipe|UnexpectedEof|TimedOut|Other)`, `Remote(4xx)`（可重试传输类）
- `fatal`: `Auth`, `PermissionDenied`, `Unsupported`, `Path`, `Command`, `Remote(5xx 权限/不存在)`

---

## 9. 已知偏差与降级清单（同步到 COMPATIBILITY.md）

1. **vsftpd TLS session reuse**：若 rustls 无法向数据连接复用 TLS session，则对要求 session reuse 的 vsftpd 配置标注为已知限制（pure-ftpd / FileZilla Server 无此要求）。
2. **FXP、代理、MODE Z、FISH、HTTP、BitTorrent、Lua module**：不实现。
3. **输出重定向与管道**：P2（脚本 `>` / `|` 视工期决定）。
4. **FTP LIST 非标准格式**：按 `Unknown` 降级，size/mtime 缺失时 mirror 按「无法判断→传输」处理。
5. **符号链接上传**：FTP 不支持；`mirror -R` 默认跳过符号链接，`-RL` 上传目标内容。
