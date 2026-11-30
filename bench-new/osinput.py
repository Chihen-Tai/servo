# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Real macOS scroll input: Quartz scroll-wheel events posted at the HID level with the cursor over the
browser's window (see `Cursor`), so the browser gets them through the window server and AppKit exactly as
from a device. `trackpad()` imitates a two-finger swipe (continuous pixel deltas with gesture phases, then
the momentum phase AppKit adds after lift-off); `wheel()` imitates mouse-wheel notches (line deltas)."""
import ctypes
import ctypes.util
import time

cg = ctypes.CDLL(ctypes.util.find_library("CoreGraphics"))
cf = ctypes.CDLL(ctypes.util.find_library("CoreFoundation"))


class CGPoint(ctypes.Structure):
    _fields_ = [("x", ctypes.c_double), ("y", ctypes.c_double)]


cg.CGEventCreateScrollWheelEvent2.restype = ctypes.c_void_p
cg.CGEventCreateScrollWheelEvent2.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_uint32,
                                              ctypes.c_int32, ctypes.c_int32, ctypes.c_int32]
cg.CGEventSetIntegerValueField.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int64]
cg.CGEventSetDoubleValueField.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_double]
cg.CGEventSetLocation.argtypes = [ctypes.c_void_p, CGPoint]
cg.CGEventPostToPid.argtypes = [ctypes.c_int32, ctypes.c_void_p]
cg.CGEventPost.argtypes = [ctypes.c_uint32, ctypes.c_void_p]
cg.CGWarpMouseCursorPosition.argtypes = [CGPoint]
cg.CGEventCreate.restype = ctypes.c_void_p
cg.CGEventCreate.argtypes = [ctypes.c_void_p]
cg.CGEventGetLocation.restype = CGPoint
cg.CGEventGetLocation.argtypes = [ctypes.c_void_p]
MODE = "hid"  # "pid" (CGEventPostToPid) would not move the cursor, but AppKit ignores such scroll events
cf.CFRelease.argtypes = [ctypes.c_void_p]

cg.CGWindowListCopyWindowInfo.restype = ctypes.c_void_p
cg.CGWindowListCopyWindowInfo.argtypes = [ctypes.c_uint32, ctypes.c_uint32]
cf.CFArrayGetCount.restype = ctypes.c_long
cf.CFArrayGetCount.argtypes = [ctypes.c_void_p]
cf.CFArrayGetValueAtIndex.restype = ctypes.c_void_p
cf.CFArrayGetValueAtIndex.argtypes = [ctypes.c_void_p, ctypes.c_long]
cf.CFDictionaryGetValue.restype = ctypes.c_void_p
cf.CFDictionaryGetValue.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
cf.CFNumberGetValue.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_void_p]


def _num(d, key):
    v = cf.CFDictionaryGetValue(d, ctypes.c_void_p.in_dll(cg, key))
    out = ctypes.c_int64()
    if v:
        cf.CFNumberGetValue(v, 4, ctypes.byref(out))  # kCFNumberSInt64Type
    return out.value


def window_of(pid):
    """The window number of the process's frontmost normal on-screen window (AppKit routes a scroll event
    to the window named in it, not to the one under the location)."""
    arr = cg.CGWindowListCopyWindowInfo(1, 0)  # on screen only, front to back
    try:
        for i in range(cf.CFArrayGetCount(arr)):
            d = cf.CFArrayGetValueAtIndex(arr, i)
            if _num(d, "kCGWindowOwnerPID") == pid and _num(d, "kCGWindowLayer") == 0:
                return _num(d, "kCGWindowNumber")
    finally:
        cf.CFRelease(arr)
    return 0


WINDOW_UNDER_POINTER, WINDOW_UNDER_POINTER_CAN_HANDLE = 91, 92
PIXEL, LINE = 0, 1
IS_CONTINUOUS, SCROLL_PHASE, MOMENTUM_PHASE = 88, 99, 123
POINT_DELTA_1, FIXED_DELTA_1 = 96, 93
BEGAN, CHANGED, ENDED = 1, 2, 4  # kCGScrollPhase*
M_BEGIN, M_CONTINUE, M_END = 1, 2, 3  # kCGMomentumScrollPhase*


def _post(pid, at, units, dy, phase=0, momentum=0, continuous=False):
    e = cg.CGEventCreateScrollWheelEvent2(None, units, 1, int(round(dy)), 0, 0)
    if continuous:
        cg.CGEventSetIntegerValueField(e, IS_CONTINUOUS, 1)
        cg.CGEventSetIntegerValueField(e, POINT_DELTA_1, int(round(dy)))
        cg.CGEventSetDoubleValueField(e, FIXED_DELTA_1, float(dy))
    cg.CGEventSetIntegerValueField(e, SCROLL_PHASE, phase)
    cg.CGEventSetIntegerValueField(e, MOMENTUM_PHASE, momentum)
    cg.CGEventSetLocation(e, CGPoint(*at))
    win = _windows.get(pid) or _windows.setdefault(pid, window_of(pid))
    cg.CGEventSetIntegerValueField(e, WINDOW_UNDER_POINTER, win)
    cg.CGEventSetIntegerValueField(e, WINDOW_UNDER_POINTER_CAN_HANDLE, win)
    if MODE == "pid":
        cg.CGEventPostToPid(pid, e)
    else:
        cg.CGEventPost(0, e)  # kCGHIDEventTap: to the window under the cursor
    cf.CFRelease(e)


_windows = {}


class Cursor:
    """Context manager: the cursor at `at` (scroll events go to the window under it), then back."""

    def __init__(self, at):
        self.at = at

    def __enter__(self):
        e = cg.CGEventCreate(None)
        self.old = cg.CGEventGetLocation(e)
        cf.CFRelease(e)
        cg.CGWarpMouseCursorPosition(CGPoint(*self.at))
        time.sleep(0.1)

    def __exit__(self, *a):
        cg.CGWarpMouseCursorPosition(self.old)


def _sleep_until(t):
    while (d := t - time.perf_counter()) > 0:
        time.sleep(min(d, 0.002))


def trackpad(pid, at, distance=1500, swipe_ms=250, hz=120, momentum_ms=900):
    """Swipe up by `distance` points (content scrolls down): a fast swipe, then momentum decaying like
    AppKit's. Deltas are negative: macOS reports content movement, so scrolling down is negative."""
    n = max(2, int(swipe_ms * hz / 1000))
    t = time.perf_counter()
    step = distance * 0.45 / n
    _post(pid, at, PIXEL, 0, BEGAN, continuous=True)
    for _ in range(n):
        t += 1 / hz
        _sleep_until(t)
        _post(pid, at, PIXEL, -step, CHANGED, continuous=True)
    _post(pid, at, PIXEL, 0, ENDED, continuous=True)
    # momentum: the remaining 55 % with exponential decay
    m = max(2, int(momentum_ms * hz / 1000))
    rest, decay = distance * 0.55, 0.96
    first = rest * (1 - decay) / (1 - decay ** m)
    for i in range(m):
        t += 1 / hz
        _sleep_until(t)
        _post(pid, at, PIXEL, -first * decay ** i, M_BEGIN if i == 0 else M_CONTINUE, continuous=True)
    _post(pid, at, PIXEL, 0, 0, M_END, continuous=True)


def wheel(pid, at, notches=6, interval_ms=120, lines=1):
    """Mouse-wheel notches scrolling down."""
    t = time.perf_counter()
    for _ in range(notches):
        _post(pid, at, LINE, -lines)
        t += interval_ms / 1000
        _sleep_until(t)
