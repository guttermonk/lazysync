"""An FTP server from before RFC 3659, for testing the `LIST -a` fallback.

`python3 -m pyftpdlib` is a *modern* server: it offers MLSD, and its LIST
shows dotfiles because it builds the listing itself rather than running `ls`.
Both of those are the opposite of the servers the fallback exists for, so the
ordinary fixture cannot test it -- a dotfile is in its listing either way.

This one is deliberately old-fashioned in exactly two ways:

  * **No MLST or MLSD.** Removed from the command table, so they are absent
    from FEAT too and `supports_mlsd` says no.
  * **LIST hides dotfiles unless asked.** Which is what `ls` does, and the
    whole reason a `.htaccess` can be invisible in a file manager while
    sitting there in the shell.

It also keeps pyftpdlib's own reading of the option: `-a` is recognised
alone, and `-a /some/path` is read as a filename. Real servers that hand the
argument to `ls` accept the second form, so between this fixture and those
the client's two attempts are both covered.

Usage: legacy_ftpd.py <port> <root> <user> <pass>
"""

import os
import sys

from pyftpdlib.authorizers import DummyAuthorizer
from pyftpdlib.filesystems import AbstractedFS
from pyftpdlib.handlers import FTPHandler
from pyftpdlib.servers import FTPServer


class HidesDotfiles(AbstractedFS):
    """`ls` without `-a`: entries beginning with a dot are not reported."""

    def listdir(self, path):
        names = super().listdir(path)
        if getattr(self.cmd_channel, "list_all", False):
            return names
        return [name for name in names if not name.startswith(".")]


class LegacyHandler(FTPHandler):
    # The command table is a class attribute, so a copy without the two
    # commands is a server that never knew them -- including in FEAT.
    proto_cmds = {
        name: spec
        for name, spec in FTPHandler.proto_cmds.items()
        if name not in ("MLST", "MLSD")
    }
    abstracted_fs = HidesDotfiles

    def pre_process_command(self, line, cmd, arg):
        # Here rather than in `process_command`, which is a layer too late:
        # pyftpdlib resolves `LIST -a` to the working directory's path before
        # dispatching, so by then the option it is being asked about is gone.
        #
        # Set on every LIST, so one `-a` cannot leave the next plain listing
        # showing dotfiles.
        if cmd == "LIST":
            self.list_all = arg.strip().lower() in ("-a", "-al", "-la")
        super().pre_process_command(line, cmd, arg)


def main():
    if len(sys.argv) != 5:
        print(__doc__.strip().splitlines()[-1], file=sys.stderr)
        return 64

    port, root, user, password = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4]

    authorizer = DummyAuthorizer()
    authorizer.add_user(user, password, os.path.abspath(root), perm="elradfmwMT")

    handler = LegacyHandler
    handler.authorizer = authorizer
    # Quiet: the fixture script reads this process's output for nothing, and a
    # banner on stdout would land in the `eval` its caller runs.
    handler.banner = "legacy test server"

    FTPServer(("127.0.0.1", int(port)), handler).serve_forever()
    return 0


if __name__ == "__main__":
    sys.exit(main())
