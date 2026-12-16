"""Small Win32 helpers shared by Windows backends and cross-platform path security.

DPI awareness uses ctypes only. Windows DACL ownership and private-path checks
use pywin32 (`win32security`), which is pinned for Windows in pyproject.toml;
on POSIX platforms the cross-platform helpers use standard uid/mode checks.
"""

from __future__ import annotations

import ctypes
from dataclasses import dataclass
import os
from pathlib import Path
import sys

# Marks our own injected events in dwExtraInfo so the input hook can tell
# agent input from real user input, like Quartz's kCGEventSourceUserData tag.
OUR_TAG = 0x05C7D1FE

_DPI_AWARE = False

# Well-known Windows SIDs (locale-independent SDDL strings).
SYSTEM_SID = "S-1-5-18"  # NT AUTHORITY\SYSTEM
ADMINS_SID = "S-1-5-32-544"  # BUILTIN\Administrators
TRUSTED_INSTALLER_SID = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"
CREATOR_OWNER_SID = "S-1-3-0"  # CREATOR OWNER

# Win32 ACE constants and write/modify/ACL-change access mask.
_WIN_ACCESS_ALLOWED_ACE_TYPE = 0
_WIN_INHERIT_ONLY_ACE = 0x08
_WIN_WRITE_MASK = (
    0x00000002  # FILE_WRITE_DATA / FILE_ADD_FILE
    | 0x00000004  # FILE_APPEND_DATA / FILE_ADD_SUBDIRECTORY
    | 0x00000010  # FILE_WRITE_EA
    | 0x00000040  # FILE_DELETE_CHILD
    | 0x00000100  # FILE_WRITE_ATTRIBUTES
    | 0x00010000  # DELETE
    | 0x00040000  # WRITE_DAC
    | 0x00080000  # WRITE_OWNER
    | 0x10000000  # GENERIC_ALL
    | 0x40000000  # GENERIC_WRITE
)


@dataclass(frozen=True)
class WinAce:
    """One decoded ACE from a Windows DACL."""

    ace_type: int
    ace_flags: int
    access_mask: int
    sid: str


@dataclass(frozen=True)
class WinSecurityInfo:
    """Owner and DACL snapshot for a Windows file or directory."""

    current_user_sid: str
    default_owner_sid: str
    owner_sid: str
    aces: tuple[WinAce, ...] | None  # None means NULL DACL (grants Everyone full control)


def ensure_dpi_aware() -> None:
    """Put the process in per-monitor DPI-aware mode (once).

    Display rects, cursor positions and mouse injection then all share the
    same physical virtual-screen pixel space instead of being virtualized by
    Windows at non-100% scaling.
    """
    global _DPI_AWARE
    if _DPI_AWARE or sys.platform != "win32":
        return
    user32 = ctypes.WinDLL("user32", use_last_error=True)
    # Windows 10 1703+ supports per-monitor awareness v2.
    set_context = getattr(user32, "SetProcessDpiAwarenessContext", None)
    if set_context and set_context(ctypes.c_void_p(-4)):
        _DPI_AWARE = True
        return

    # Earlier builds support v1. If the host already set a DPI mode, Windows
    # rejects changes. Verify that the current mode still gives physical pixels.
    shcore = ctypes.WinDLL("shcore", use_last_error=True)
    per_monitor = 2
    if shcore.SetProcessDpiAwareness(per_monitor) != 0:
        current = ctypes.c_int()
        if shcore.GetProcessDpiAwareness(None, ctypes.byref(current)) != 0 or current.value != per_monitor:
            raise RuntimeError("Per-monitor DPI awareness unavailable. Run Freefall in a fresh Python process.")
    _DPI_AWARE = True


def _import_win32security():
    import ntsecuritycon
    import win32api
    import win32security

    return win32api, win32security, ntsecuritycon


def windows_acl_available() -> bool:
    """True when native Windows ACL checks can run on this platform."""
    if sys.platform != "win32":
        return False
    try:
        _import_win32security()
    except ImportError:
        return False
    return True


def _get_win_security(path: Path) -> WinSecurityInfo:
    """Read owner, current-process SIDs, and DACL entries for `path` on Windows."""
    win32api, win32security, _ = _import_win32security()
    token = win32security.OpenProcessToken(win32api.GetCurrentProcess(), win32security.TOKEN_QUERY)
    try:
        user_sid = win32security.ConvertSidToStringSid(
            win32security.GetTokenInformation(token, win32security.TokenUser)[0]
        )
        default_owner_sid = win32security.ConvertSidToStringSid(
            win32security.GetTokenInformation(token, win32security.TokenOwner)
        )
    finally:
        win32api.CloseHandle(token)

    sd = win32security.GetFileSecurity(
        str(path),
        win32security.OWNER_SECURITY_INFORMATION | win32security.DACL_SECURITY_INFORMATION,
    )
    owner_sid = win32security.ConvertSidToStringSid(sd.GetSecurityDescriptorOwner())
    dacl = sd.GetSecurityDescriptorDacl()
    if dacl is None:
        return WinSecurityInfo(user_sid, default_owner_sid, owner_sid, None)

    aces: list[WinAce] = []
    for idx in range(dacl.GetAceCount()):
        (ace_type, ace_flags), access_mask, sid = dacl.GetAce(idx)
        aces.append(WinAce(ace_type, ace_flags, access_mask, win32security.ConvertSidToStringSid(sid)))
    return WinSecurityInfo(user_sid, default_owner_sid, owner_sid, tuple(aces))


def _is_trusted_win_security(info: WinSecurityInfo) -> bool:
    """True when only the current user, Administrators, SYSTEM, or TrustedInstaller
    own the object and can write/modify/replace it."""
    trusted = {info.current_user_sid, info.default_owner_sid, SYSTEM_SID, ADMINS_SID, TRUSTED_INSTALLER_SID}
    if info.owner_sid not in trusted or info.aces is None:
        return False
    for ace in info.aces:
        if ace.ace_type != _WIN_ACCESS_ALLOWED_ACE_TYPE:
            continue
        if (ace.ace_flags & _WIN_INHERIT_ONLY_ACE) and ace.sid == CREATOR_OWNER_SID:
            continue
        if (ace.access_mask & _WIN_WRITE_MASK) and ace.sid not in trusted:
            return False
    return True


def _classify_private_win_security(info: WinSecurityInfo) -> str:
    """Classify a Windows directory/file DACL for private user data:

    - "private": owned by this user (or default process owner) and only this user
      (or SYSTEM) has any allow ACE.
    - "tightenable": owned by this user, others may have read/list access (or
      Administrators inherited access), and no unprivileged principal can write.
    - "unsafe": owned by someone else, NULL DACL, or an unprivileged principal
      has write/modify/delete/ACL permissions.
    """
    self_owners = {info.current_user_sid, info.default_owner_sid}
    if info.owner_sid not in self_owners or info.aces is None:
        return "unsafe"

    private_sids = {info.current_user_sid, SYSTEM_SID}
    trusted_writers = {info.current_user_sid, info.default_owner_sid, SYSTEM_SID, ADMINS_SID}
    has_other_access = False
    for ace in info.aces:
        if ace.ace_type != _WIN_ACCESS_ALLOWED_ACE_TYPE:
            continue
        if (ace.ace_flags & _WIN_INHERIT_ONLY_ACE) and ace.sid == CREATOR_OWNER_SID:
            continue
        if ace.sid not in private_sids:
            if (ace.access_mask & _WIN_WRITE_MASK) and ace.sid not in trusted_writers:
                return "unsafe"
            has_other_access = True
    return "tightenable" if has_other_access else "private"


def is_trusted_windows_path(path: str | Path) -> bool:
    """Windows equivalent of POSIX root/owner-only writable check for executables and folders."""
    if not windows_acl_available():
        return False
    try:
        info = _get_win_security(Path(path))
    except Exception:
        return False
    return _is_trusted_win_security(info)


def restrict_path_to_owner(path: str | Path) -> None:
    """Restrict `path` to the current user only (protected owner-only DACL on Windows,
    0700/0600 on POSIX)."""
    p = Path(path)
    if sys.platform != "win32":
        p.chmod(0o700 if p.is_dir() else 0o600)
        return

    win32api, win32security, ntsecuritycon = _import_win32security()
    token = win32security.OpenProcessToken(win32api.GetCurrentProcess(), win32security.TOKEN_QUERY)
    try:
        user_sid = win32security.GetTokenInformation(token, win32security.TokenUser)[0]
    finally:
        win32api.CloseHandle(token)

    dacl = win32security.ACL()
    inherit = win32security.OBJECT_INHERIT_ACE | win32security.CONTAINER_INHERIT_ACE if p.is_dir() else 0
    dacl.AddAccessAllowedAceEx(win32security.ACL_REVISION, inherit, ntsecuritycon.FILE_ALL_ACCESS, user_sid)
    win32security.SetNamedSecurityInfo(
        str(p),
        win32security.SE_FILE_OBJECT,
        win32security.DACL_SECURITY_INFORMATION | win32security.PROTECTED_DACL_SECURITY_INFORMATION,
        None,
        None,
        dacl,
        None,
    )


def is_owner_only_acl(path: str | Path) -> bool:
    """True when `path` is owned by the current user and accessible only to them."""
    p = Path(path)
    if sys.platform != "win32":
        try:
            st = p.stat()
        except OSError:
            return False
        return st.st_uid == os.getuid() and (st.st_mode & 0o077) == 0

    if not windows_acl_available():
        return False
    try:
        info = _get_win_security(p)
    except Exception:
        return False
    return _classify_private_win_security(info) == "private"


def ensure_private_dir(path: str | Path, *, parents: bool = True) -> Path:
    """Create `path` as an owner-only directory when it does not already exist."""
    p = Path(path)
    if sys.platform != "win32":
        p.mkdir(mode=0o700, parents=parents, exist_ok=True)
        return p

    existed = p.exists()
    p.mkdir(parents=parents, exist_ok=True)
    if not existed and windows_acl_available():
        restrict_path_to_owner(p)
    return p


def verify_private_dir(path: str | Path, *, label: str = "") -> Path:
    """Ensure `path` exists and is private to this user.

    If it already exists with read-only access for others (e.g. default umask
    or inherited read ACL), tighten it. If others can write to it, refuse with
    PermissionError without modifying its permissions.
    """
    p = Path(path)
    name = label or str(p)
    if sys.platform != "win32":
        p.mkdir(mode=0o700, exist_ok=True)
        info = p.stat()
        if info.st_uid == os.getuid() and info.st_mode & 0o077 and not info.st_mode & 0o022:
            # Made earlier under the default umask: others could read it but never
            # write to it, so nothing can have been planted and tightening is safe.
            p.chmod(0o700)
            info = p.stat()
        if info.st_uid != os.getuid() or info.st_mode & 0o077:
            raise PermissionError(f"{name} must be private (0700)")
        return p

    if not windows_acl_available():
        raise PermissionError(f"{name} must be private")

    existed = p.exists()
    p.mkdir(parents=True, exist_ok=True)
    if not existed:
        restrict_path_to_owner(p)
        return p

    try:
        state = _classify_private_win_security(_get_win_security(p))
    except Exception as exc:
        raise PermissionError(f"{name} must be private") from exc
    if state == "private":
        return p
    if state == "tightenable":
        restrict_path_to_owner(p)
        if _classify_private_win_security(_get_win_security(p)) == "private":
            return p
    raise PermissionError(f"{name} must be private")


def open_private_file(path: str | Path, flags: int) -> int:
    """Open/create a file with owner-only permissions (0600 on POSIX, owner-only DACL on Windows)."""
    p = Path(path)
    if sys.platform != "win32":
        return os.open(p, flags, 0o600)

    existed = p.exists()
    fd = os.open(p, flags, 0o600)
    if not existed and windows_acl_available():
        try:
            restrict_path_to_owner(p)
        except Exception:
            os.close(fd)
            raise
    return fd
