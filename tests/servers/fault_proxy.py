#!/usr/bin/env python3
"""S3 FTP fault-injection TCP proxy (TEST_FIXTURES.md §1.2).

Rewrites PASV/EPSV replies so that passive data connections also pass through
the proxy, enabling byte-accurate fault injection:
  --drop-after BYTES             close a data connection after N client->server bytes
  --drop-response-after BYTES    close a data connection after N server->client bytes
  --drop-on-stream N             only inject drop on the N-th data stream (1-based)
  --latency MS                   per-chunk delay on data connections
  --disable-cmd REST,MLSD,...    answer 502 for selected control commands
  --log FILE                     append structured event lines for assertions
"""

import argparse
import re
import socket
import sys
import threading
import time

FTP_VERBS = {
    "USER", "PASS", "ACCT", "CWD", "CDUP", "SMNT", "REIN", "QUIT", "PORT",
    "EPRT", "PASV", "EPSV", "TYPE", "STRU", "MODE", "RETR", "STOR", "STOU",
    "APPE", "ALLO", "REST", "RNFR", "RNTO", "ABOR", "DELE", "RMD", "MKD",
    "PWD", "XPWD", "LIST", "NLST", "SITE", "SYST", "STAT", "HELP", "NOOP",
    "MLSD", "MLST", "OPTS", "FEAT", "SIZE", "MDTM", "MFMT", "AUTH", "PBSZ",
    "PROT", "CCC", "XCUP", "XCWD", "XMKD", "XRMD",
}

CHUNK = 65536


class Proxy:
    def __init__(self, args):
        self.args = args
        self.disabled = {
            v.strip().upper()
            for v in (args.disable_cmd or "").split(",")
            if v.strip()
        }
        self.lock = threading.Lock()
        self.data_map = {}  # proxy_data_port -> upstream_data_port
        self.control_active = False
        self.active_data = 0
        self.max_data = 0
        self.total_data = 0
        self.listeners = []
        self.log_fp = open(args.log, "a", buffering=1, encoding="utf-8") if args.log else None

    def log(self, event: str) -> None:
        line = f"{time.time():.6f} {event}\n"
        with self.lock:
            if self.log_fp:
                self.log_fp.write(line)

    def serve_forever(self) -> None:
        srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        srv.bind(("127.0.0.1", self.args.listen))
        srv.listen(64)
        self.log(f"PROXY_LISTEN {self.args.listen} -> {self.args.upstream}")
        try:
            while True:
                conn, addr = srv.accept()
                threading.Thread(
                    target=self.handle_connection, args=(conn, addr), daemon=True
                ).start()
        finally:
            srv.close()
            for l in self.listeners:
                try:
                    l.close()
                except OSError:
                    pass
            if self.log_fp:
                self.log_fp.close()

    def handle_connection(self, conn: socket.socket, addr) -> None:
        # Every connection accepted on the main listening port is a control
        # channel; data connections arrive on separate per-PASV listeners.
        try:
            self.handle_control(conn)
        except Exception as exc:
            self.log(f"CONN_ERROR {type(exc).__name__}: {exc}")
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def open_data_listener(self, upstream_port: int) -> int:
        """Allocate a proxy-side listening port mapped to `upstream_port`."""
        l = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        l.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        l.bind(("127.0.0.1", 0))
        l.listen(4)
        proxy_port = l.getsockname()[1]
        with self.lock:
            self.data_map[proxy_port] = upstream_port
            self.listeners.append(l)
        self.log(f"DATA_LISTEN proxy={proxy_port} upstream={upstream_port}")
        threading.Thread(target=self.accept_data, args=(l, proxy_port), daemon=True).start()
        return proxy_port

    def accept_data(self, l: socket.socket, proxy_port: int) -> None:
        try:
            conn, _ = l.accept()
            with self.lock:
                up_port = self.data_map.pop(proxy_port, None)
            try:
                l.close()
            except OSError:
                pass
            if up_port is None:
                self.log(f"DATA_NO_UPSTREAM proxy={proxy_port}")
                conn.close()
                return
            self.handle_data(conn, up_port)
        except OSError:
            pass

    def upstream(self, port=None) -> socket.socket:
        up = socket.create_connection(("127.0.0.1", port or self.args.upstream), timeout=10)
        up.settimeout(None)
        return up

    def rewrite_passive(self, line: str):
        """Return (rewritten_line, upstream_data_port) for a 227/229 reply."""
        m = re.search(r"\((\d+),(\d+),(\d+),(\d+),(\d+),(\d+)\)", line)
        if m:
            up_port = int(m.group(5)) * 256 + int(m.group(6))
            p = self.open_data_listener(up_port)
            return (
                f"227 Entering passive mode (127,0,0,1,{p // 256},{p % 256}).\r\n",
                up_port,
            )
        m = re.search(r"\(\|\|\|(\d+)\|\)", line)
        if m:
            up_port = int(m.group(1))
            p = self.open_data_listener(up_port)
            return f"229 Entering Extended Passive Mode (|||{p}|)\r\n", up_port
        return None, None

    def relay(self, src: socket.socket, dst: socket.socket, limit, tag: str, latency_ms: int,
              stop: threading.Event, stream_id: int):
        total = 0
        drop_here = limit is not None and (
            self.args.drop_on_stream is None or stream_id == self.args.drop_on_stream
        )
        try:
            while not stop.is_set():
                want = CHUNK
                if drop_here:
                    want = min(want, limit - total)
                    if want <= 0:
                        self.log(f"DROP {tag} after {total} bytes")
                        stop.set()
                        return
                data = src.recv(want)
                if not data:
                    return
                if latency_ms > 0:
                    time.sleep(latency_ms / 1000.0)
                dst.sendall(data)
                total += len(data)
                if drop_here and total >= limit:
                    self.log(f"DROP {tag} after {total} bytes")
                    stop.set()
                    return
        except OSError:
            pass
        finally:
            try:
                dst.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    def handle_data(self, conn: socket.socket, upstream_port: int) -> None:
        conn.settimeout(None)
        with self.lock:
            self.active_data += 1
            self.total_data += 1
            self.max_data = max(self.max_data, self.active_data)
            active, maximum, total = self.active_data, self.max_data, self.total_data
        self.log(f"DATA_OPEN active={active} max={maximum} total={total} upstream={upstream_port}")
        try:
            up = self.upstream(upstream_port)
        except OSError as exc:
            self.log(f"DATA_UPSTREAM_FAIL {exc}")
            return
        stop = threading.Event()
        t1 = threading.Thread(
            target=self.relay,
            args=(conn, up, self.args.drop_after, "DATA_C2S", self.args.latency, stop, total),
            daemon=True,
        )
        t2 = threading.Thread(
            target=self.relay,
            args=(up, conn, self.args.drop_response_after, "DATA_S2C", self.args.latency, stop, total),
            daemon=True,
        )
        t1.start()
        t2.start()
        t1.join()
        t2.join()
        stop.set()
        for s in (conn, up):
            try:
                s.close()
            except OSError:
                pass
        with self.lock:
            self.active_data -= 1
            active = self.active_data
        self.log(f"DATA_CLOSE active={active}")

    def handle_control(self, conn: socket.socket) -> None:
        with self.lock:
            self.control_active = True
        try:
            self._handle_control(conn)
        finally:
            with self.lock:
                self.control_active = False

    def _handle_control(self, conn: socket.socket) -> None:
        conn.settimeout(None)
        try:
            up = self.upstream()
        except OSError as exc:
            self.log(f"CTRL_UPSTREAM_FAIL {exc}")
            return
        stop = threading.Event()

        def s2c():
            try:
                while not stop.is_set():
                    data = up.recv(CHUNK)
                    if not data:
                        break
                    text = data.decode("utf-8", "replace")
                    for line in text.splitlines():
                        if line.startswith(("227 ", "229 ")):
                            rewritten, up_port = self.rewrite_passive(line)
                            if rewritten:
                                self.log(f"PASSIVE {line} -> {rewritten.strip()} up={up_port}")
                                data = data.replace(
                                    line.encode("utf-8"),
                                    rewritten.strip().encode("utf-8"),
                                )
                    conn.sendall(data)
            except OSError:
                pass
            finally:
                stop.set()
                for s in (conn, up):
                    try:
                        s.shutdown(socket.SHUT_WR)
                    except OSError:
                        pass

        threading.Thread(target=s2c, daemon=True).start()
        buf = b""
        try:
            while not stop.is_set():
                data = conn.recv(CHUNK)
                if not data:
                    break
                buf += data
                while b"\r\n" in buf:
                    line, buf = buf.split(b"\r\n", 1)
                    verb = line.split(b" ", 1)[0].decode("ascii", "ignore").upper()
                    self.log(f"CMD {line.decode('utf-8', 'replace')}")
                    if verb in self.disabled:
                        conn.sendall(b"502 Command not implemented\r\n")
                        continue
                    up.sendall(line + b"\r\n")
        except OSError:
            pass
        finally:
            stop.set()
            for s in (conn, up):
                try:
                    s.close()
                except OSError:
                    pass


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--listen", type=int, required=True)
    ap.add_argument("--upstream", type=int, required=True)
    ap.add_argument("--drop-after", type=int, default=None)
    ap.add_argument("--drop-response-after", type=int, default=None)
    ap.add_argument("--drop-on-stream", type=int, default=None)
    ap.add_argument("--latency", type=int, default=0, help="milliseconds per data chunk")
    ap.add_argument("--disable-cmd", default="", help="comma-separated FTP verbs")
    ap.add_argument("--log", default=None)
    args = ap.parse_args()
    Proxy(args).serve_forever()
    return 0


if __name__ == "__main__":
    sys.exit(main())
