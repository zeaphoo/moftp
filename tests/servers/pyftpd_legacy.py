#!/usr/bin/env python3
"""S2 degraded pyftpdlib server (TEST_FIXTURES.md §1): no MLSD/REST/SIZE/MDTM,
mixed POSIX + DOS LIST output.
"""

import argparse
import datetime
import os
import stat
import sys
from pathlib import Path

from pyftpdlib.authorizers import DummyAuthorizer
from pyftpdlib.handlers import FTPHandler
from pyftpdlib.servers import FTPServer


class LegacyHandler(FTPHandler):
    mixed_list = True
    disabled = set()

    def ftp_LIST(self, path):
        if not self.mixed_list:
            return super().ftp_LIST(path)
        # pyftpdlib passes a *real* filesystem path to ftp_* handlers.
        try:
            if self.fs.isdir(path):
                real_dir = path
                listing = sorted(self.run_as_current_user(self.fs.listdir, real_dir))
            else:
                self.fs.lstat(path)
                real_dir = os.path.dirname(path) or "/"
                listing = [os.path.basename(path)]
        except Exception as err:
            self.respond(f"550 {err}.")
            return None

        lines = []
        for idx, name in enumerate(listing):
            full = os.path.join(real_dir, name)
            try:
                st = os.lstat(full)
            except OSError:
                continue
            mtime = datetime.datetime.fromtimestamp(st.st_mtime, datetime.timezone.utc)
            if idx % 2 == 0:
                # POSIX style
                kind = "d" if stat.S_ISDIR(st.st_mode) else "-"
                perms = "".join(
                    "rwx"[i % 3] if st.st_mode & (1 << (8 - i)) else "-" for i in range(9)
                )
                size = 4096 if stat.S_ISDIR(st.st_mode) else st.st_size
                lines.append(
                    f"{kind}{perms} 1 owner group {size} "
                    f"{mtime:%Y-%m-%d %H:%M} {name}\r\n"
                )
            else:
                # DOS style
                if stat.S_ISDIR(st.st_mode):
                    lines.append(f"01-01-26  12:00AM       <DIR>          {name}\r\n")
                else:
                    lines.append(
                        f"01-01-26  12:00AM {st.st_size:>14} {name}\r\n"
                    )
        self.push_dtp_data("".join(lines).encode(self.encoding, self.unicode_errors), cmd="LIST")
        return path


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--root", type=Path, required=True)
    ap.add_argument("--user", default="testuser")
    ap.add_argument("--pass", dest="password", default="testpass")
    ap.add_argument("--no-mlsd", action="store_true")
    ap.add_argument("--no-rest", action="store_true")
    ap.add_argument("--no-size", action="store_true")
    ap.add_argument("--no-mdtm", action="store_true")
    ap.add_argument("--no-utf8", action="store_true")
    args = ap.parse_args()

    disabled = set()
    if args.no_mlsd:
        disabled |= {"MLSD", "MLST"}
    if args.no_rest:
        disabled.add("REST")
    if args.no_size:
        disabled.add("SIZE")
    if args.no_mdtm:
        disabled.add("MDTM")
    if args.no_utf8:
        disabled.add("OPTS")

    LegacyHandler.disabled = disabled
    LegacyHandler.proto_cmds = {
        k: v for k, v in FTPHandler.proto_cmds.items() if k not in disabled
    }
    LegacyHandler.banner = "moftp legacy test server ready (no MLSD/REST)"

    authorizer = DummyAuthorizer()
    authorizer.add_user(args.user, args.password, str(args.root), perm="elradfmwMT")
    handler = type("ConfiguredLegacyHandler", (LegacyHandler,), {
        "authorizer": authorizer,
    })
    server = FTPServer(("127.0.0.1", args.port), handler)
    server.serve_forever()
    return 0


if __name__ == "__main__":
    sys.exit(main())
