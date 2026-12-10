# Run with: uv run --no-project --with asyncssh python tests/loopback.py
import asyncio
import os
from pathlib import Path
import subprocess
import tempfile

import asyncssh


async def main():
    with tempfile.TemporaryDirectory(prefix="project-ssh-test-") as directory:
        home = Path(directory)
        remote = home / "remote"
        for name in ("alpha", "beta", "gamma"):
            (remote / "site" / name).mkdir(parents=True)
        host_key = asyncssh.generate_private_key("ssh-ed25519")
        client_key = asyncssh.generate_private_key("ssh-ed25519")
        identity_file = home / "id_ed25519"
        identity_file.write_bytes(client_key.export_private_key())
        if os.name == "nt":
            owner = subprocess.check_output(["whoami"], text=True).strip()
            subprocess.run(["icacls", str(identity_file), "/inheritance:r", "/grant:r", f"{owner}:(F)"],
                           check=True, stdout=subprocess.DEVNULL)
            subprocess.run(["icacls", str(identity_file), "/remove", "*S-1-3-4"],
                           check=True, stdout=subprocess.DEVNULL)
        else:
            identity_file.chmod(0o600)
        authorized = home / "authorized_keys"
        authorized.write_bytes(client_key.export_public_key())
        listener = await asyncssh.listen(
            "127.0.0.1", 0, server_host_keys=[host_key], authorized_client_keys=str(authorized),
            sftp_factory=lambda channel: asyncssh.SFTPServer(channel, chroot=os.fsencode(remote)),
        )
        port = listener.get_port()
        known = home / "known_hosts"
        known.write_bytes(f"[127.0.0.1]:{port} ".encode() + host_key.export_public_key())
        config = home / "config"
        config.write_text(
            f'Host loopback-test\n  HostName 127.0.0.1\n  Port {port}\n  User tester\n'
            f'  IdentityFile "{identity_file.as_posix()}"\n  IdentitiesOnly yes\n'
            f'  UserKnownHostsFile "{known.as_posix()}"\n', encoding="utf-8",
        )
        try:
            launched = await asyncio.create_subprocess_exec(
                "cargo", "test", "--offline", "--test", "sync", "loopback_upload", "--", "--ignored", "--nocapture",
                env={**os.environ, "SSH_E2E_CONFIG": str(config), "SSH_E2E_REMOTE": str(remote)},
            )
            result = await launched.wait()
            if result != 0 or not os.environ.get("PROJECT_SSH_PLAYWRIGHT"):
                return result
            desktop = await asyncio.create_subprocess_exec(
                "node", "tests/desktop.mjs",
                env={**os.environ, "SSH_E2E_CONFIG": str(config), "SSH_E2E_REMOTE": str(remote)},
            )
            return await desktop.wait()
        finally:
            listener.close()
            await listener.wait_closed()


if __name__ == "__main__":
    raise SystemExit(asyncio.run(main()))
