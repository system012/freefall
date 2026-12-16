"""~/.freefall holds the brain's control socket, so it must stay private (0700 / owner-only ACL)."""

import sys

import pytest

from freefall import _win32
from freefall.server import socket_path
from freefall.tasks import TaskStore


def mode(path):
    return path.stat().st_mode & 0o777


def _win_set_everyone_access(path, access_mask: int) -> None:
    """Grant the current user full control and Everyone `access_mask` on Windows."""
    win32api, win32security, ntsecuritycon = _win32._import_win32security()
    token = win32security.OpenProcessToken(win32api.GetCurrentProcess(), win32security.TOKEN_QUERY)
    try:
        user_sid = win32security.GetTokenInformation(token, win32security.TokenUser)[0]
    finally:
        win32api.CloseHandle(token)
    everyone_sid = win32security.ConvertStringSidToSid("S-1-1-0")
    dacl = win32security.ACL()
    inherit = win32security.OBJECT_INHERIT_ACE | win32security.CONTAINER_INHERIT_ACE if path.is_dir() else 0
    dacl.AddAccessAllowedAceEx(win32security.ACL_REVISION, inherit, ntsecuritycon.FILE_ALL_ACCESS, user_sid)
    dacl.AddAccessAllowedAceEx(win32security.ACL_REVISION, inherit, access_mask, everyone_sid)
    win32security.SetNamedSecurityInfo(
        str(path),
        win32security.SE_FILE_OBJECT,
        win32security.DACL_SECURITY_INFORMATION | win32security.PROTECTED_DACL_SECURITY_INFORMATION,
        None,
        None,
        dacl,
        None,
    )


@pytest.fixture
def home(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("USERPROFILE", str(tmp_path))
    return tmp_path


def test_task_store_creates_a_private_data_dir(home):
    TaskStore(home / ".freefall" / "tasks.sqlite").close()
    if sys.platform == "win32":
        assert _win32.is_owner_only_acl(home / ".freefall")
    else:
        assert mode(home / ".freefall") == 0o700


def test_cli_then_brain_works_on_a_fresh_home(home):
    TaskStore(home / ".freefall" / "tasks.sqlite").close()
    expected = "control-8765.json" if sys.platform == "win32" else "control-8765.sock"
    assert socket_path(8765) == home / ".freefall" / expected


def test_brain_tightens_a_dir_others_could_only_read(home):
    target = home / ".freefall"
    if sys.platform == "win32":
        target.mkdir()
        _, _, ntsecuritycon = _win32._import_win32security()
        _win_set_everyone_access(target, ntsecuritycon.FILE_GENERIC_READ)
        assert not _win32.is_owner_only_acl(target)
        socket_path(8765)
        assert _win32.is_owner_only_acl(target)
    else:
        target.mkdir(mode=0o755)
        target.chmod(0o755)
        socket_path(8765)
        assert mode(target) == 0o700


@pytest.mark.parametrize("unsafe", [0o775, 0o777, 0o757])
def test_brain_still_refuses_a_dir_others_could_write(home, unsafe):
    target = home / ".freefall"
    target.mkdir()
    if sys.platform == "win32":
        _, _, ntsecuritycon = _win32._import_win32security()
        mask = ntsecuritycon.FILE_ALL_ACCESS if unsafe == 0o777 else ntsecuritycon.FILE_GENERIC_WRITE
        _win_set_everyone_access(target, mask)
        with pytest.raises(PermissionError):
            socket_path(8765)
        assert not _win32.is_owner_only_acl(target)
    else:
        target.chmod(unsafe)
        with pytest.raises(PermissionError):
            socket_path(8765)
        assert mode(target) == unsafe


# ------------------------------------------------ cross-platform Windows ACL unit tests
_USER = "S-1-5-21-1000-2000-3000-1001"
_OTHER = "S-1-5-21-1000-2000-3000-1002"
_EVERYONE = "S-1-1-0"
_READ_ONLY = 0x00120089  # FILE_GENERIC_READ
_WRITE = 0x00000002  # FILE_WRITE_DATA
_FULL = 0x001F01FF  # FILE_ALL_ACCESS


def test_windows_private_acl_classification():
    # Strictly owner (+ SYSTEM) only -> private.
    private = _win32.WinSecurityInfo(
        _USER,
        _USER,
        _USER,
        (
            _win32.WinAce(0, 0, _FULL, _USER),
            _win32.WinAce(0, 0, _FULL, _win32.SYSTEM_SID),
        ),
    )
    assert _win32._classify_private_win_security(private) == "private"

    # Elevated admin process whose default owner is Administrators -> still recognized as self-owned.
    elevated_private = _win32.WinSecurityInfo(
        _USER,
        _win32.ADMINS_SID,
        _win32.ADMINS_SID,
        (_win32.WinAce(0, 0, _FULL, _USER),),
    )
    assert _win32._classify_private_win_security(elevated_private) == "private"

    # Others can only read (or Administrators inherited access) -> tightenable.
    readable = _win32.WinSecurityInfo(
        _USER,
        _USER,
        _USER,
        (
            _win32.WinAce(0, 0, _FULL, _USER),
            _win32.WinAce(0, 0, _READ_ONLY, _EVERYONE),
        ),
    )
    assert _win32._classify_private_win_security(readable) == "tightenable"

    # Others can write, NULL DACL, or wrong owner -> unsafe.
    writable = _win32.WinSecurityInfo(
        _USER,
        _USER,
        _USER,
        (
            _win32.WinAce(0, 0, _FULL, _USER),
            _win32.WinAce(0, 0, _WRITE, _EVERYONE),
        ),
    )
    assert _win32._classify_private_win_security(writable) == "unsafe"
    assert _win32._classify_private_win_security(_win32.WinSecurityInfo(_USER, _USER, _USER, None)) == "unsafe"
    assert (
        _win32._classify_private_win_security(
            _win32.WinSecurityInfo(_USER, _USER, _OTHER, (_win32.WinAce(0, 0, _FULL, _USER),))
        )
        == "unsafe"
    )


def test_windows_verify_private_dir_tightens_or_refuses(tmp_path, monkeypatch):
    target = tmp_path / ".freefall"
    target.mkdir()
    state = {
        "info": _win32.WinSecurityInfo(
            _USER,
            _USER,
            _USER,
            (_win32.WinAce(0, 0, _FULL, _USER), _win32.WinAce(0, 0, _READ_ONLY, _EVERYONE)),
        )
    }
    tightened: list[str] = []

    def fake_restrict(path):
        tightened.append(str(path))
        state["info"] = _win32.WinSecurityInfo(_USER, _USER, _USER, (_win32.WinAce(0, 0, _FULL, _USER),))

    monkeypatch.setattr(_win32.sys, "platform", "win32")
    monkeypatch.setattr(_win32, "windows_acl_available", lambda: True)
    monkeypatch.setattr(_win32, "_get_win_security", lambda path: state["info"])
    monkeypatch.setattr(_win32, "restrict_path_to_owner", fake_restrict)

    assert _win32.verify_private_dir(target, label="~/.freefall") == target
    assert tightened == [str(target)]

    # Writable by Everyone must raise PermissionError without tightening.
    tightened.clear()
    state["info"] = _win32.WinSecurityInfo(
        _USER,
        _USER,
        _USER,
        (_win32.WinAce(0, 0, _FULL, _USER), _win32.WinAce(0, 0, _WRITE, _EVERYONE)),
    )
    with pytest.raises(PermissionError):
        _win32.verify_private_dir(target, label="~/.freefall")
    assert tightened == []
