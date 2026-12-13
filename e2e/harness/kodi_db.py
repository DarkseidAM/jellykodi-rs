"""MyVideos150.db creation (Kodi 22 schema) and read-only query helpers."""

import pathlib, sqlite3

def make_myvideos150(db_path: pathlib.Path, repo_root: pathlib.Path) -> None:
    schema = (repo_root / "src" / "sync" / "myvideos149.sql").read_text()
    conn = sqlite3.connect(db_path)
    try:
        conn.executescript(schema)
        conn.execute("UPDATE version SET idVersion = 150")
        conn.commit()
    finally:
        conn.close()

def rows(db_path, sql, params=()):
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        return conn.execute(sql, params).fetchall()
    finally:
        conn.close()

def scalar(db_path, sql, params=()):
    result = rows(db_path, sql, params)
    return result[0][0] if result else None
