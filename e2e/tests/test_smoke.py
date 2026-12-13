def test_repo_layout(repo_root):
    assert (repo_root / "Cargo.toml").is_file()
    assert (repo_root / "plugin.video.jellykodi" / "default.py").is_file()
