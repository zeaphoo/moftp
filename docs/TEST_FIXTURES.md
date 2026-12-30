# 测试夹具与验收断言（TEST FIXTURES）

> 所有 WBS 验收标准都应能在本文件定义的环境中机械复现。
> 脚本位置：`tests/server_matrix.sh`、`tests/contract.rs`、`tests/e2e.rs`、`tests/diff_vs_lftp.sh`。

---

## 1. 测试服务器矩阵

| 编号 | 服务端 | 覆盖能力 | 启动方式（由 `server_matrix.sh` 封装） |
|---|---|---|---|
| S1 | `pyftpdlib`（标准） | FEAT/MLSD/SIZE/MDTM/REST STOR/EPSV/PASV、被动/主动 | `python3 -m pyftpdlib -p 21001 -d /tmp/moftp/ftp_root -u testuser -P testpass -w` |
| S2 | `pyftpdlib`（降级，自定义脚本） | 禁用 MLSD、禁用 REST、禁用 SIZE/MDTM、返回混合 LIST 格式 | `tests/servers/pyftpd_legacy.py --port 21002 --root ... --no-mlsd --no-rest` |
| S3 | `pyftpdlib`（故障注入代理） | 传输到 N 字节后断开数据连接、慢速限速、随机 4xx | `tests/servers/fault_proxy.py --listen 21003 --upstream 21001 --drop-after 524288` |
| S4 | `vsftpd`（TLS） | 显式 FTPS + `require_ssl_reuse=YES` | Docker/`vsftpd.conf`：`listen=YES, local_enable=YES, write_enable=YES, ssl_enable=YES, require_ssl_reuse=YES, rsa_cert_file=..., rsa_private_key_file=..., pasv_enable=YES, pasv_min_port=21100, pasv_max_port=21120` |
| S5 | `pure-ftpd`（或第二套 pyftpdlib TLS） | 隐式 FTPS（990 风格）、无 session reuse 要求 | `pure-ftpd --tls=2 -p 21005 -P 127.0.0.1 ...` |
| S6 | OpenSSH `sshd`（隔离实例） | SFTP 密码 + 公钥 + `internal-sftp` + `known_hosts` | 见 §1.1 |
| S7 | `LocalFs` | 本地后端与契约基线 | 无需服务 |

### 1.1 隔离 sshd 启动（非 root、高端口）

```bash
ROOT=/tmp/moftp/sftp
mkdir -p "$ROOT/home/testuser/.ssh" "$ROOT/etc" "$ROOT/run"
ssh-keygen -t ed25519 -N '' -f "$ROOT/etc/host_key"
ssh-keygen -t ed25519 -N '' -f "$ROOT/etc/client_key"
cat "$ROOT/etc/client_key.pub" > "$ROOT/home/testuser/.ssh/authorized_keys"
cat > "$ROOT/etc/sshd_config" <<EOF
Port 22001
HostKey $ROOT/etc/host_key
PidFile $ROOT/run/sshd.pid
UsePAM no
PasswordAuthentication yes
PubkeyAuthentication yes
KbdInteractiveAuthentication no
PermitRootLogin no
Subsystem sftp internal-sftp
AuthorizedKeysFile $ROOT/home/testuser/.ssh/authorized_keys
ChrootDirectory none
StrictModes no
AllowUsers testuser
LogLevel VERBOSE
EOF
/usr/sbin/sshd -f "$ROOT/etc/sshd_config" -D -e &
# 密码账号：用容器或系统已有测试用户；若无法创建系统用户，则仅跑公钥认证并标记密码认证用例跳过
```

> 测试脚本在启动前用 `ssh-keyscan -p 22001 127.0.0.1` 生成 `known_hosts` 供客户端校验用例使用。

### 1.2 Python 故障注入代理（S3）

`tests/servers/fault_proxy.py` 实现 TCP 转发：
- `--drop-after <bytes>`：客户端→服务端方向收到指定字节后关闭连接（模拟下载中断）；
- `--drop-response-after <bytes>`：服务端→客户端方向收到指定字节后关闭数据连接（模拟下载到 50% 断线）；
- `--latency <ms>`：每包延迟，用于验证超时与进度显示；
- `--disable-cmd REST,MLSD,SIZE,MDTM`：对客户端命令返回 `502 Command not implemented`，模拟降级服务端。

---

## 2. 标准数据集（`tests/fixtures/tree/`）

用于 `contract`、`e2e`、`diff_vs_lftp`，所有文件通过脚本以固定种子生成（内容可重复、SHA256 固定）。

```
tree/
├── README.txt                   12 B    ASCII，普通文件
├── hello world.txt              37 B    文件名含空格
├── 中文-测试.txt                128 B   中文文件名（UTF-8）
├── gbk-文件名.txt               256 B   GBK 编码文件名（仅编码测试集）
├── .hidden                      64 B    点文件（-a 才可见）
├── empty.bin                    0 B     空文件
├── resume.bin                   1048576 B (1 MiB) 确定性伪随机，断点续传用
├── big.bin                      20971520 B (20 MiB) pget 分块用
├── exec.sh                      45 B    0755 权限
├── link.txt -> README.txt               相对符号链接
├── dir_link -> sub1                     目录符号链接
├── sub1/
│   ├── a.txt                    100 B
│   ├── b.log                    200 B   被 --exclude=*.log 排除
│   └── deep/
│       ├── c.dat                300 B
│       └── empty_dir/                   空目录
└── sub2/
    └── d.txt                    400 B
```

**固定时间戳**：生成脚本将所有文件 mtime 设为 `2026-01-01 00:00:00 UTC`，仅 `newer_src/` 副本中需更新的文件设为 `2026-06-01 00:00:00 UTC`，保证 `-n`/`--newer-than` 判定确定性。

**SHA256 清单**：`tests/fixtures/tree.sha256`，所有断言通过比对清单完成（而非仅比对文件大小）。

---

## 3. 契约测试矩阵（`tests/contract.rs`）

对 `S7, S1, S4(显式TLS), S5(隐式TLS), S6` 每个后端执行相同测试集：

| 用例 | 操作 | 断言 |
|---|---|---|
| C01 | `pwd` | 返回绝对路径，与 URL path 一致 |
| C02 | `cwd("sub1")` → `pwd` → `cdup` → `pwd` | 路径正确；历史栈长度 2；`cd -` 回到 `sub1` |
| C03 | `list(None)` / `list(Some("sub1"))` | 含全部预期条目；size/perms/mtime 与夹具一致；中文/空格文件名正确；不含 `.`/`..`；按名称排序 |
| C04 | `stat("README.txt")` / `stat("sub1/")` | kind/size 准确 |
| C05 | `mkdir("new/sub", true)` | 递归创建成功；重复调用（`-f` 语义）不报错 |
| C06 | `write_from("upload.bin", 0, reader)` | 写入 1 MiB 伪随机；`size == 1048576`；SHA256 一致 |
| C07 | `write_from("upload.bin", 524288, reader_tail)` | 仅尾部 512 KiB 被追加/覆盖至 1 MiB；整体 SHA256 与源一致 |
| C08 | `read_range("resume.bin", 524288, Some(262144))` | 返回 262144 字节，等于源文件 `[524288, 786432)` |
| C09 | `read_range("resume.bin", 0, None)` | 返回完整 1 MiB，SHA256 一致 |
| C10 | `rename("a.txt", "a2.txt")` | 源不存在、目标内容一致 |
| C11 | `chmod("exec.sh", 0o644)` | stat perms 为 0o644（FTP 需 S2/支持 SITE CHMOD 的服务端，否则标记 SKIP） |
| C12 | `symlink`/`readlink` | SFTP 通过；FTP 按 caps 标记 SKIP |
| C13 | `remove("upload.bin")` / `rmdir("new/sub")`（先删文件） | 目标不存在 |
| C14 | `raw_command("FEAT")` / `site("CHMOD ...")` | 返回多行响应（仅 `caps.raw_command=true`） |
| C15 | `noop()` / `close()` ×2 / `reconnect()` | 无 panic、无错误，关闭后命令返回 `NotConnected` |

**能力差异处理**：`caps` 中未启用的能力对应用例标记 `SKIP` 并在报告中列出，不计失败；但 S1/S6 必须全部 PASS（除明确不支持的 `chown` on FTP）。

---

## 4. 端到端场景（`tests/e2e.rs`）

每个场景在 **S1（FTP）** 与 **S6（SFTP）** 上各跑一遍；命令同时支持 `-c` 与 `-f` 两种执行模式。

### E1 完整交互闭环
```
open <url>
ls -la
cd sub1
get a.txt -o /tmp/out/a.txt
put /tmp/out/a.txt -o a_upload.txt
chmod 0644 a_upload.txt
mv a_upload.txt a_moved.txt
size a_moved.txt
mdtm a_moved.txt
rm -f a_moved.txt
cdup
du -sh
find -d 2
bye
```
**断言**：退出码 0；本地 `a.txt` SHA256 一致；远端最终文件树与预期一致；`find` 输出按路径排序且深度 ≤2。

### E2 断点续传（下载 + 上传）
```
# 代理 S3 在传 524288 B 后断开
get -c resume.bin -o /tmp/out/resume.bin
# 重试（moftp 内部自动重试 + 手动再执行一次验证幂等）
get -c resume.bin -o /tmp/out/resume.bin
put -c /tmp/out/resume.bin -o resume_up.bin   # 先 truncate 远端至 524288 B 模拟部分上传
```
**断言**：① 协议日志含 `REST 524288`；② 最终本地/远端 SHA256 == `resume.bin`；③ 第二次 `get -c` 输出 `already downloaded` 且传输 0 字节；④ 无残留 `.moftp-tmp-*`；⑤ 自动重试次数 ≤ `net:max-retries`。

### E3 pget 多连接与续传
```
set pget:default-n 4
pget -n 4 big.bin -o /tmp/out/big.bin
# 代理在 pget 下载过程中断开，随后：
pget -n 4 -c big.bin -o /tmp/out/big.bin
```
**断言**：① 日志出现 4 个并发数据连接/FTP 登录；② `<local>.lftp-pget-status` 在中断时存在、完成后被删除；③ 最终 SHA256 == `big.bin`；④ 无 `.moftp-part-*` 残留。

### E4 mirror 下载 / 上传 / 删除 / 过滤 / 幂等
```
mirror --exclude=*.log --exclude-glob=.hidden -P 3 /tmp/moftp/mirror_down
mirror --dry-run /tmp/moftp/mirror_down
mirror -R --delete --exclude=*.bak /tmp/moftp/mirror_up remote_up
```
**断言**：① 下载目录不含 `b.log`/`.hidden`，含空目录 `deep/empty_dir`，符号链接类型/目标正确；② `--dry-run` 第二次输出为空；③ `mirror` 连续执行两次第二次传输数为 0；④ `mirror -R --delete` 删除目标多余文件、保留被 `--exclude=*.bak` 保护的文件；⑤ 与 `lftp mirror --dry-run` 输出集合一致（见 §5）。

### E5 作业、队列与取消
```
get big.bin -o /tmp/out/j1.bin &
queue get resume.bin -o /tmp/out/q1.bin
queue get README.txt -o /tmp/out/q2.bin
jobs
wait
queue start
wait
kill all
```
**断言**：`jobs` 显示编号与状态；`wait` 返回后两文件 SHA256 一致；取消的作业无残留临时文件；`net:connection-limit=2` 下活跃连接峰值 ≤2。

### E6 脚本、别名、变量与书签
```
set ftp:passive-mode yes
set cmd:prompt "\u@\h:\p> "
alias ll ls -la
bookmark add mysite <url>
open mysite
ll sub1
source -e "echo from-source"
eval echo hello
glob --exist *.txt && echo ok
exit 0
```
**断言**：`-c`、`-f` 两种模式均退出 0；`ll` 展开正确；书签文件不含明文密码；`glob --exist` 退出码正确。

---

## 5. 与 lftp 差分测试（`tests/diff_vs_lftp.sh`）

```bash
# 同一测试集、同一服务端、两份独立本地目录
lftp -c "open <url>; mirror ...; ..."   # 生成 /tmp/diff/lftp/
moftp -c "open <url>; mirror ...; ..." # 生成 /tmp/diff/moftp/
diff -r --no-dereference /tmp/diff/lftp /tmp/diff/moftp
# dry-run 集合比对
lftp -c "open <url>; mirror --dry-run ..."  | sort > /tmp/diff/lftp.plan
moftp -c "open <url>; mirror --dry-run ..." | sort > /tmp/diff/moftp.plan
diff /tmp/diff/lftp.plan /tmp/diff/moftp.plan
```

**差分维度**：
1. 文件树结构（目录、空目录、符号链接类型与目标）
2. 每个普通文件的 SHA256 与权限位
3. `mirror --dry-run` / `--script=-` 的动作集合
4. 脚本退出码（`0`/`1`/`2`）
5. `ls -l` 与 `du -a` 输出（忽略空白与列宽差异后逐行比对）

**允许差异**（记录在 `COMPATIBILITY.md`）：支持/不支持的 `set` 变量、进度条文本、时间格式细微差别、明确排除的命令。

---

## 6. 自动化测试阈值与 CI 策略

| 项 | 阈值 / 策略 |
|---|---|
| 单元测试 | `cargo test --workspace --lib`，无外部依赖，必须全绿 |
| 契约/E2E | `cargo test --workspace --test contract --test e2e`；若 `MOFTP_TEST_SERVERS=1` 未设置则自动 `SKIP` |
| 限流断言 | 使用 1 MiB / 100 KiB/s，允许 ±25%（本地回环抖动）；核心断言是「10 并发下总速率 ≤ 上限 ×1.25」而非精确耗时 |
| 并发断言 | 在代理侧统计同时打开的连接数，峰值 ≤ `net:connection-limit` |
| 超时 | 单用例上限 60s，防止协议死锁挂住 CI |
| 清理 | `server_matrix.sh` 使用 `trap` 保证退出时杀掉全部服务与子进程、删除 `/tmp/moftp` |
| 差分测试 | `MOFTP_DIFF_LFTP=1` 时启用（需本机安装 lftp），输出差异报告但不阻断非兼容项 |
