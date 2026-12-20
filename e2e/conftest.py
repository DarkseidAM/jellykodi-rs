import pathlib
import re
import pytest
import shutil
import tempfile

from e2e.harness.addon import run_plugin as run_addon_plugin
from e2e.harness.kodi_db import make_myvideos150
from e2e.harness.kodi_home import KodiHome
from e2e.harness.ipc import ipc_send
from e2e.harness.recorder import KodiRecorder
from e2e.harness.sidecar import build_sidecar, ensure_binary

def _artifacts_dir() -> pathlib.Path:
    # Repo-local capture target for failing tests' logs (uploaded by the CI
    # host job; gitignored and cleared at session start).
    return pathlib.Path(__file__).resolve().parents[1] / "e2e-artifacts"

def pytest_configure(config):
    shutil.rmtree(_artifacts_dir(), ignore_errors=True)

def _stash_failure_logs(item) -> None:
    """Copy a failing test's temp-home logs into e2e-artifacts/.

    Runs from pytest_runtest_makereport, i.e. BEFORE kodi_home teardown
    rmtree's the temp root. Best effort only: a failing copy must never
    mask the test failure.
    """
    try:
        home = getattr(item, "funcargs", {}).get("kodi_home")
        if home is None:
            return
        logs = sorted(pathlib.Path(home.profile).glob("*.log"))
        if not logs:
            return
        dest = _artifacts_dir() / re.sub(r"[^A-Za-z0-9_.-]+", "_", item.nodeid)
        dest.mkdir(parents=True, exist_ok=True)
        for log in logs:
            shutil.copy2(log, dest / log.name)
    except Exception:
        pass

@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_makereport(item, call):
    outcome = yield
    report = outcome.get_result()
    if report.failed and report.when in ("setup", "call"):
        _stash_failure_logs(item)

@pytest.fixture(scope="session")
def repo_root() -> pathlib.Path:
    return pathlib.Path(__file__).resolve().parents[1]

@pytest.fixture(scope="session")
def fake_jellyfin():
    import asyncio, threading
    from e2e.fakejellyfin.app import start_fake
    from e2e.fixtures.library import build_library
    loop = asyncio.new_event_loop()
    ready = threading.Event()
    holder = {}
    def runner():
        asyncio.set_event_loop(loop)
        try:
            holder["fake"] = loop.run_until_complete(start_fake(build_library()))
            ready.set()
            loop.run_forever()
        except BaseException as exc:
            holder["error"] = exc
            ready.set()
        finally:
            loop.close()
    thread = threading.Thread(target=runner, daemon=True)
    thread.start()
    if not ready.wait(30):
        raise RuntimeError("fake_jellyfin failed to start within 30s")
    if "error" in holder:
        raise RuntimeError(f"fake_jellyfin failed to start: {holder['error']!r}") from holder["error"]
    yield holder["fake"]
    loop.call_soon_threadsafe(loop.stop)
    thread.join(10)

@pytest.fixture()
def kodi_home(repo_root):
    # Unix sockets cap sun_path at 108 bytes and the fixed profile layout
    # (.../userdata/addon_data/plugin.video.jellykodi/jellykodi.sock = 58 bytes)
    # cannot fit under pytest's deep tmp_path dirs, so the home lives at a short
    # per-test temp root instead (cleaned up when the fixture tears down).
    root = pathlib.Path(tempfile.mkdtemp(prefix="e2e-kh-"))
    try:
        home = KodiHome(root)
        make_myvideos150(home.database / "MyVideos150.db", repo_root)
        yield home
    finally:
        shutil.rmtree(root, ignore_errors=True)

@pytest.fixture()
def sidecar(repo_root, kodi_home, fake_jellyfin):
    sc = build_sidecar(repo_root, kodi_home, fake_jellyfin.base_url)
    try:
        sc.wait_ready()
        yield sc
    finally:
        sc.stop()

@pytest.fixture()
def ipc(sidecar):
    def _ipc(command: str, timeout: float = 30.0):
        return ipc_send(sidecar.socket_path, command, timeout)
    return _ipc

@pytest.fixture()
def recorder(kodi_home):
    return KodiRecorder(kodi_home)

@pytest.fixture()
def run_plugin(repo_root, kodi_home, recorder):
    # The addon sources (default.py, version_match.py, resources/) must live in
    # the temp addon layout before the loader can exec them.
    kodi_home.install_addon(repo_root, ensure_binary(repo_root))
    def _run_plugin(query, argv3: str = "", handle: int = 42):
        return run_addon_plugin(kodi_home.addon_dir, recorder, query, argv3=argv3, handle=handle)
    return _run_plugin
