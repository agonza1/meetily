#!/usr/bin/env python3
"""Register the stably signed local Meetily Calendar helper for this user."""
import argparse
import hashlib
import os
import plistlib
import ssl
import stat
import subprocess
import tempfile
from pathlib import Path

LABEL = "com.meetily.transcript-qa.calendar-credentials"


def verify(binary, requirement):
    subprocess.run(
        ["/usr/bin/codesign", "--verify", "--strict", f"-R={requirement}", str(binary)],
        check=True,
    )


def install_file(path, contents, mode):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as temporary:
        temporary_path = Path(temporary.name)
        try:
            temporary.write(contents)
            temporary.flush()
            os.fchmod(temporary.fileno(), mode)
            # Do not replace a file installed by a concurrent invocation.
            os.link(temporary_path, path)
        finally:
            temporary_path.unlink()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="The signed helper executable")
    options = parser.parse_args()
    if os.getuid() == 0:
        parser.error("Install the helper from the signed-in user's account.")
    os.umask(0o077)

    local = Path.home() / "Library/Application Support/Meetily Local Build"
    identity = local / "meetily-local-signing.pem"
    fingerprint = hashlib.sha1(ssl.PEM_cert_to_DER_cert(identity.read_text())).hexdigest()
    requirement = f'identifier "{LABEL}" and certificate leaf = H"{fingerprint}"'
    verify(options.binary, requirement)

    folder = local / "Calendar Helper"
    folder.mkdir(mode=0o700, exist_ok=True)
    if folder.is_symlink() or folder.stat().st_uid != os.getuid() or stat.S_IMODE(folder.stat().st_mode) != 0o700:
        parser.error("The helper directory must be private to the signed-in user.")
    binary = folder / "meetily-calendar-credential-helper"
    if not os.path.lexists(binary):
        install_file(binary, options.binary.read_bytes(), 0o700)
    if binary.is_symlink() or not binary.is_file() or binary.stat().st_uid != os.getuid():
        parser.error("The installed helper must be a user-owned executable.")
    verify(binary, requirement)
    # Preserve the executable already trusted by the Keychain, even when a new
    # Meetily build supplies a signed copy.
    if binary.read_bytes() != options.binary.read_bytes():
        print("Keeping the verified helper already installed for this account.")

    directory = Path.home() / "Library/LaunchAgents"
    directory.mkdir(mode=0o700, exist_ok=True)
    plist = directory / f"{LABEL}.plist"
    expected = {"Label": LABEL, "ProgramArguments": [str(binary)], "MachServices": {LABEL: True}}
    if not os.path.lexists(plist):
        install_file(plist, plistlib.dumps(expected), 0o600)
    if plist.is_symlink() or not plist.is_file() or plistlib.loads(plist.read_bytes()) != expected:
        parser.error("An existing launch agent differs from the Meetily configuration.")

    domain = f"gui/{os.getuid()}"
    service = f"{domain}/{LABEL}"
    launchctl = "/bin/launchctl"
    status = subprocess.run([launchctl, "print", service], capture_output=True, text=True)
    if status.returncode == 0:
        if f"path = {plist}" not in status.stdout or f"program = {binary}" not in status.stdout:
            parser.error("Another job has registered the Meetily Calendar service name.")
    else:
        subprocess.run([launchctl, "bootstrap", domain, str(plist)], check=True)
    print("Registered the Mac-only Calendar helper. It starts on demand.")


if __name__ == "__main__":
    main()
