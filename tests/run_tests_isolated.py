"""Run Tk/Win32 GUI unit tests on an isolated hidden Win32 desktop (CreateDesktopW).

Guarantees ZERO visible window flashes, ZERO foreground steals, and ZERO cursor/focus interference
on the user's active interactive desktop while executing real Win32/Tk assertions.
"""

from __future__ import annotations

import argparse
import ctypes
from ctypes import wintypes
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import uuid


class _STARTUPINFOW(ctypes.Structure):
    _fields_ = [
        ("cb", wintypes.DWORD),
        ("lpReserved", wintypes.LPWSTR),
        ("lpDesktop", wintypes.LPWSTR),
        ("lpTitle", wintypes.LPWSTR),
        ("dwX", wintypes.DWORD),
        ("dwY", wintypes.DWORD),
        ("dwXSize", wintypes.DWORD),
        ("dwYSize", wintypes.DWORD),
        ("dwXCountChars", wintypes.DWORD),
        ("dwYCountChars", wintypes.DWORD),
        ("dwFillAttribute", wintypes.DWORD),
        ("dwFlags", wintypes.DWORD),
        ("wShowWindow", wintypes.WORD),
        ("cbReserved2", wintypes.WORD),
        ("lpReserved2", ctypes.c_void_p),
        ("hStdInput", wintypes.HANDLE),
        ("hStdOutput", wintypes.HANDLE),
        ("hStdError", wintypes.HANDLE),
    ]


class _JOBOBJECT_BASIC_LIMIT_INFORMATION(ctypes.Structure):
    _fields_ = [
        ("PerProcessUserTimeLimit", ctypes.c_int64),
        ("PerJobUserTimeLimit", ctypes.c_int64),
        ("LimitFlags", wintypes.DWORD),
        ("MinimumWorkingSetSize", ctypes.c_size_t),
        ("MaximumWorkingSetSize", ctypes.c_size_t),
        ("ActiveProcessLimit", wintypes.DWORD),
        ("Affinity", ctypes.c_size_t),
        ("PriorityClass", wintypes.DWORD),
        ("SchedulingClass", wintypes.DWORD),
    ]


class _IO_COUNTERS(ctypes.Structure):
    _fields_ = [
        ("ReadOperationCount", ctypes.c_uint64),
        ("WriteOperationCount", ctypes.c_uint64),
        ("OtherOperationCount", ctypes.c_uint64),
        ("ReadTransferCount", ctypes.c_uint64),
        ("WriteTransferCount", ctypes.c_uint64),
        ("OtherTransferCount", ctypes.c_uint64),
    ]


class _JOBOBJECT_EXTENDED_LIMIT_INFORMATION(ctypes.Structure):
    _fields_ = [
        ("BasicLimitInformation", _JOBOBJECT_BASIC_LIMIT_INFORMATION),
        ("IoInfo", _IO_COUNTERS),
        ("ProcessMemoryLimit", ctypes.c_size_t),
        ("JobMemoryLimit", ctypes.c_size_t),
        ("PeakProcessMemoryUsed", ctypes.c_size_t),
        ("PeakJobMemoryUsed", ctypes.c_size_t),
    ]


class _PROCESS_INFORMATION(ctypes.Structure):
    _fields_ = [
        ("hProcess", wintypes.HANDLE),
        ("hThread", wintypes.HANDLE),
        ("dwProcessId", wintypes.DWORD),
        ("dwThreadId", wintypes.DWORD),
    ]


def _quote_win_arg(arg: str) -> str:
    if not arg or any(ch in arg for ch in ' \t\n\v"'):
        escaped = arg.replace('"', '\\"')
        return f'"{escaped}"'
    return arg


def run_on_hidden_desktop(
    py_exe: str,
    py_args: list[str],
    cwd: Path,
    timeout_sec: int = 180,
) -> int:
    if os.name != "nt":
        proc = subprocess.run([py_exe, *py_args], cwd=str(cwd), timeout=timeout_sec)
        return int(proc.returncode)

    u32 = ctypes.WinDLL("user32", use_last_error=True)
    k32 = ctypes.WinDLL("kernel32", use_last_error=True)

    u32.CreateDesktopW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.LPCWSTR,
        ctypes.c_void_p,
        wintypes.DWORD,
        wintypes.DWORD,
        ctypes.c_void_p,
    ]
    u32.CreateDesktopW.restype = wintypes.HANDLE
    u32.CloseDesktop.argtypes = [wintypes.HANDLE]
    u32.CloseDesktop.restype = wintypes.BOOL

    k32.CreateProcessW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.LPWSTR,
        ctypes.c_void_p,
        ctypes.c_void_p,
        wintypes.BOOL,
        wintypes.DWORD,
        ctypes.c_void_p,
        wintypes.LPCWSTR,
        ctypes.POINTER(_STARTUPINFOW),
        ctypes.POINTER(_PROCESS_INFORMATION),
    ]
    k32.CreateProcessW.restype = wintypes.BOOL
    k32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
    k32.WaitForSingleObject.restype = wintypes.DWORD
    k32.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
    k32.GetExitCodeProcess.restype = wintypes.BOOL
    k32.TerminateProcess.argtypes = [wintypes.HANDLE, wintypes.UINT]
    k32.TerminateProcess.restype = wintypes.BOOL
    k32.CloseHandle.argtypes = [wintypes.HANDLE]
    k32.CloseHandle.restype = wintypes.BOOL
    k32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
    k32.CreateJobObjectW.restype = wintypes.HANDLE
    k32.SetInformationJobObject.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD]
    k32.SetInformationJobObject.restype = wintypes.BOOL
    k32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
    k32.AssignProcessToJobObject.restype = wintypes.BOOL
    k32.TerminateJobObject.argtypes = [wintypes.HANDLE, wintypes.UINT]
    k32.TerminateJobObject.restype = wintypes.BOOL
    k32.ResumeThread.argtypes = [wintypes.HANDLE]
    k32.ResumeThread.restype = wintypes.DWORD

    desk_name = f"ag_mon_iso_{os.getpid()}_{uuid.uuid4().hex[:8]}"
    GENERIC_ALL = 0x10000000
    hdesk = u32.CreateDesktopW(desk_name, None, None, 0, GENERIC_ALL, None)
    if not hdesk:
        raise RuntimeError(f"CreateDesktopW failed with Win32 error {ctypes.get_last_error()}")

    with tempfile.TemporaryDirectory(prefix="ag_iso_test_") as tmp:
        out_path = Path(tmp) / "output.log"
        # Wrap target python command via a tiny launcher that redirects stdout/stderr to out_path
        wrapper = Path(tmp) / "run_child.py"
        wrapper.write_text(
            "import subprocess, sys\n"
            "out_f = sys.argv[1]\n"
            "cmd = sys.argv[2:]\n"
            "with open(out_f, 'wb') as fh:\n"
            "    p = subprocess.run(cmd, stdout=fh, stderr=subprocess.STDOUT)\n"
            "raise SystemExit(p.returncode)\n",
            encoding="utf-8",
        )
        full_cmd = [sys.executable, str(wrapper), str(out_path), py_exe, *py_args]
        cmdline = " ".join(_quote_win_arg(a) for a in full_cmd)
        buf = ctypes.create_unicode_buffer(cmdline)

        si = _STARTUPINFOW()
        si.cb = ctypes.sizeof(_STARTUPINFOW)
        si.lpDesktop = desk_name
        pi = _PROCESS_INFORMATION()

        CREATE_NO_WINDOW = 0x08000000
        CREATE_SUSPENDED = 0x00000004
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x00002000
        JobObjectExtendedLimitInformation = 9
        hjob = k32.CreateJobObjectW(None, None)
        if hjob:
            jinfo = _JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
            jinfo.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            k32.SetInformationJobObject(
                hjob,
                JobObjectExtendedLimitInformation,
                ctypes.byref(jinfo),
                ctypes.sizeof(jinfo),
            )
        try:
            ok = k32.CreateProcessW(
                None,
                buf,
                None,
                None,
                False,
                CREATE_NO_WINDOW | CREATE_SUSPENDED,
                None,
                str(cwd),
                ctypes.byref(si),
                ctypes.byref(pi),
            )
            if not ok:
                raise RuntimeError(f"CreateProcessW failed with Win32 error {ctypes.get_last_error()}")
            try:
                if hjob:
                    k32.AssignProcessToJobObject(hjob, pi.hProcess)
                k32.ResumeThread(pi.hThread)
                wait_rc = k32.WaitForSingleObject(pi.hProcess, max(1000, int(timeout_sec * 1000)))
                if wait_rc == 0x00000102:  # WAIT_TIMEOUT
                    if hjob:
                        k32.TerminateJobObject(hjob, 124)
                    k32.TerminateProcess(pi.hProcess, 124)
                    k32.WaitForSingleObject(pi.hProcess, 5000)
                    print(f"[run_tests_isolated] Timed out after {timeout_sec}s", file=sys.stderr)
                    if out_path.exists():
                        sys.stdout.write(out_path.read_text(encoding="utf-8", errors="replace"))
                    return 124
                ec = wintypes.DWORD(1)
                k32.GetExitCodeProcess(pi.hProcess, ctypes.byref(ec))
                if out_path.exists():
                    sys.stdout.write(out_path.read_text(encoding="utf-8", errors="replace"))
                return int(ec.value)
            finally:
                if hjob:
                    k32.TerminateJobObject(hjob, 0)
                k32.CloseHandle(pi.hProcess)
                k32.CloseHandle(pi.hThread)
        finally:
            if hjob:
                k32.CloseHandle(hjob)
            u32.CloseDesktop(hdesk)


def main() -> int:
    parser = argparse.ArgumentParser(description="Run unittest suite on an isolated hidden Win32 desktop.")
    parser.add_argument("--python", default=sys.executable, help="Target Python executable")
    parser.add_argument("--utf8-zero", action="store_true", help="Pass -X utf8=0 (for Python 3.9 regression)")
    parser.add_argument("--pattern", default="test_*.py", help="unittest discovery pattern")
    parser.add_argument("--verbose", action="store_true", help="Pass -v to unittest")
    parser.add_argument("--timeout", type=int, default=180, help="Timeout in seconds")
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    py_args: list[str] = []
    if args.utf8_zero:
        py_args.extend(["-X", "utf8=0"])
    py_args.extend(["-m", "unittest", "discover", "-s", "tests", "-p", args.pattern])
    if args.verbose:
        py_args.append("-v")
    return run_on_hidden_desktop(args.python, py_args, cwd=repo_root, timeout_sec=args.timeout)


if __name__ == "__main__":
    raise SystemExit(main())
