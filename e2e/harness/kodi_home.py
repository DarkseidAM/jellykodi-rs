"""Temp Kodi home layout for the e2e harness (profile, Database, temp, addon)."""

import pathlib, shutil

class KodiHome:
    def __init__(self, root: pathlib.Path):
        self.root = root
        self.profile = root / "userdata" / "addon_data" / "plugin.video.jellykodi"
        self.database = root / "userdata" / "Database"
        self.temp = root / "temp"
        self.addon_dir = root / "addons" / "plugin.video.jellykodi"
        for p in (self.profile, self.database, self.temp, self.addon_dir):
            p.mkdir(parents=True, exist_ok=True)

    def install_addon(self, repo_root: pathlib.Path, binary: pathlib.Path) -> None:
        src = repo_root / "plugin.video.jellykodi"
        for path in src.glob("*.py"):
            shutil.copy2(path, self.addon_dir / path.name)
        shutil.copy2(src / "addon.xml", self.addon_dir / "addon.xml")
        shutil.copytree(src / "resources", self.addon_dir / "resources", dirs_exist_ok=True)
        bin_dir = self.addon_dir / "bin"
        bin_dir.mkdir(exist_ok=True)
        shutil.copy2(binary, bin_dir / "jellykodi-rs")
        (bin_dir / "jellykodi-rs").chmod(0o755)
