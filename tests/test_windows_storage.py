"""Offline Windows storage regression tests with disposable profiles."""

import importlib.util
import json
import os
import sys
import time
from pathlib import Path
from types import SimpleNamespace

import pytest

from freefall.server import windows_memory as wm


@pytest.fixture
def bridge(tmp_path, monkeypatch):
    monkeypatch.setattr(Path, "home", lambda: tmp_path)
    if sys.platform != "win32":
        monkeypatch.setattr(wm, "_windows_session_bytes", lambda data, **kw: data[::-1])
    monkeypatch.setattr(sys, "path", sys.path.copy())
    monkeypatch.setitem(
        sys.modules,
        "native",
        SimpleNamespace(
            apps=None,
            dismissible_dialog=None,
            focus_bound_app=None,
            prepare_bound_app=None,
            screens=None,
            u=None,
        ),
    )
    src = Path(__file__).resolve().parents[1] / "clients/windows-app/bridge.py"
    spec = importlib.util.spec_from_file_location("storage_bridge", src)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def append(bridge, text="new"):
    bridge.record_history_entry({"text": text}, status="done", result="ok", started=time.time())


def seed(bridge, n=50):
    path = bridge._history_path()
    bridge._save_history([dict(id=str(i), title="old", status="done", startedAt=n - i) for i in range(n)])
    return path


def test_permission_failure_preserves_50_and_recovers_once(bridge, monkeypatch):
    path = seed(bridge)
    before = path.read_bytes()
    with monkeypatch.context() as mp:
        original = Path.open

        def deny(self, mode="r", *args, **kwargs):
            if self == path and "r" in mode:
                raise PermissionError
            return original(self, mode, *args, **kwargs)

        mp.setattr(Path, "open", deny)
        append(bridge)
        with pytest.raises(bridge.Failure):
            bridge.handle_history({"action": "list"})
        with pytest.raises(bridge.Failure):
            bridge.handle_history({"action": "clear"})
    assert path.read_bytes() == before
    for _ in range(2):
        items = bridge.handle_history({"action": "list"})["items"]
        assert len(items) == 51
        assert items[0]["title"] == "new"
        assert items[1:] == json.loads(before)


@pytest.mark.parametrize("bad", [b"", b"{", b"{}", b"[null]", b"[{}]"])
def test_bad_history_is_not_empty(bridge, bad):
    path = seed(bridge)
    path.write_bytes(bad)
    append(bridge)
    assert path.read_bytes() == bad


def test_stale_memory_cannot_lose_preferences_or_override_opt_out(bridge):
    session = wm.Memory("ark")
    settings = wm.Memory("ark")
    settings.update(dict(action="add", text="use blue"))
    session.record("report")
    assert wm.Memory("ark").preferences == ["use blue"]
    settings.update(dict(action="toggle", enabled=False))
    session.record("ignored")
    reopened = wm.Memory("ark")
    assert not reopened.enabled and reopened.tasks == ["report"]


def test_retention(bridge):
    path = seed(bridge, 200)
    append(bridge)
    assert len(json.loads(path.read_bytes())) == 200


def test_failed_replace_and_decrypt_keep_memory(bridge, monkeypatch):
    store = wm.Memory("ark")
    store.record("first")
    before = store.path.read_bytes()
    with monkeypatch.context() as mp:

        def fail(*args):
            raise PermissionError

        mp.setattr(os, "replace", fail)
        with pytest.raises(PermissionError):
            store.update(dict(action="clear"))
    assert store.tasks == ["first"]
    assert store.path.read_bytes() == before
    assert not list(store.path.parent.glob("*.tmp"))
    store.path.write_bytes(b"invalid")
    with pytest.raises((ValueError, OSError)):
        store.record("second")
    assert store.path.read_bytes() == b"invalid"


def test_timeout_preserves_data_and_pending_is_not_replayed_after_clear(bridge, monkeypatch):
    path = seed(bridge)
    before = path.read_bytes()
    with wm.storage.locked(path), monkeypatch.context() as mp:
        ticks = iter([0, 3])
        mp.setattr(wm.storage, "time", SimpleNamespace(monotonic=lambda: next(ticks)))
        append(bridge)
    assert path.read_bytes() == before
    assert len(bridge.handle_history({})["items"]) == 51
    bridge.handle_history({"action": "clear"})
    assert not bridge.handle_history({})["items"]


def test_old_byte_thresholds_do_not_discard_valid_records(bridge):
    memory = wm.Memory("ark")
    data = dict(enabled=True, tasks=["first"], preferences=[])
    raw = memory.tag + b" " * (256 * 1024) + json.dumps(data).encode()
    memory.path.write_bytes(wm._windows_session_bytes(raw, protect=True))
    assert wm.Memory("ark").tasks == ["first"]
    path = seed(bridge)
    path.write_bytes(b" " * (512 * 1024) + path.read_bytes())
    append(bridge)
    assert len(bridge.handle_history({})["items"]) == 51


@pytest.mark.skipif(os.name != "nt", reason="Windows security descriptor")
def test_windows_private_acl_and_shared_directory_rejected(bridge):
    import win32security as sec

    path = seed(bridge)
    before = path.read_bytes()
    assert len(bridge.handle_history({})["items"]) == 50
    for target in (path, path.parent, path.with_suffix(".lock")):
        sd = sec.GetFileSecurity(str(target), sec.OWNER_SECURITY_INFORMATION | sec.DACL_SECURITY_INFORMATION)
        acl = sd.GetSecurityDescriptorDacl()
        assert acl.GetAceCount() == 1
        assert acl.GetAce(0)[2] == sd.GetSecurityDescriptorOwner()
    directory = str(path.parent)
    original = sec.GetFileSecurity(directory, sec.DACL_SECURITY_INFORMATION)
    try:
        acl = original.GetSecurityDescriptorDacl()
        acl.AddAccessAllowedAce(sec.ACL_REVISION, 2, sec.CreateWellKnownSid(sec.WinWorldSid))
        modified = sec.SECURITY_DESCRIPTOR()
        modified.SetSecurityDescriptorDacl(True, acl, False)
        sec.SetFileSecurity(directory, sec.DACL_SECURITY_INFORMATION, modified)
        with pytest.raises(PermissionError):
            wm.Memory("ark")
        with pytest.raises(bridge.Failure):
            bridge.handle_history({"action": "clear"})
        assert path.read_bytes() == before
    finally:
        sec.SetFileSecurity(directory, sec.DACL_SECURITY_INFORMATION, original)
