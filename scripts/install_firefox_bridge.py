"""Register the ArchiveSift Native Messaging host for the current Firefox user."""

import argparse
import json
import os
from pathlib import Path

HOST = "org.archivesift.firefox"
EXTENSION = "firefox-bridge@archivesift"


def directory() -> Path:
    if os.name == "nt":
        return Path(os.environ["APPDATA"]) / "ArchiveSift" / "Firefox"
    return Path.home() / ".mozilla" / "native-messaging-hosts"


def write_json(path: Path, data: dict) -> None:
    temporary = path.with_suffix(".tmp")
    temporary.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    temporary.replace(path)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", type=Path, required=True)
    parser.add_argument("--archive-root", type=Path, required=True)
    parser.add_argument("--downloads-root", type=Path, required=True)
    parser.add_argument("--routes", type=Path, required=True)
    args = parser.parse_args()

    archive = args.archive_root.resolve(strict=True)
    downloads = args.downloads_root.resolve(strict=True)
    executable = args.host.resolve(strict=True)
    routes = json.loads(args.routes.read_text(encoding="utf-8-sig"))
    if not archive.joinpath("data", "app-config.json").is_file():
        parser.error("Archive root must contain data/app-config.json.")
    if not downloads.is_dir() or not executable.is_file():
        parser.error("Supply the Firefox download directory and the built native host.")
    if not isinstance(routes, list) or not routes:
        parser.error("Supply a nonempty local Firefox route list.")

    settings = directory()
    settings.mkdir(parents=True, exist_ok=True)
    manifest = settings / f"{HOST}.json"
    write_json(settings / "firefox-native-config.json", {
        "archive_root": str(archive),
        "downloads_root": str(downloads),
        "routes": routes,
    })
    write_json(manifest, {
        "name": HOST,
        "description": "ArchiveSift Firefox bridge",
        "type": "stdio",
        "path": str(executable),
        "allowed_extensions": [EXTENSION],
    })
    if os.name == "nt":
        import winreg
        name = r"Software\Mozilla\NativeMessagingHosts" + "\\" + HOST
        with winreg.CreateKey(winreg.HKEY_CURRENT_USER, name) as key:
            winreg.SetValueEx(key, "", 0, winreg.REG_SZ, str(manifest))
    print("Firefox native host registered for the current user.")


if __name__ == "__main__":
    main()
