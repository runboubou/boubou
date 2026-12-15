"""Match a DXGI adapter and node to a full CUDA_VISIBLE_DEVICES UUID."""

import ctypes
import os
from ctypes import POINTER, byref, c_char, c_int, c_uint
from ctypes.wintypes import MAX_PATH
from uuid import UUID


class CUuuid(ctypes.Structure):
    _fields_ = [("bytes", c_char * 16)]


def _driver():
    # Use an absolute path even if a different nvcuda.dll is already loaded.
    # LOAD_LIBRARY_SEARCH_SYSTEM32 also restricts the dependency search.
    system_directory = ctypes.WinDLL("kernel32.dll", winmode=0x800).GetSystemDirectoryW
    system_directory.argtypes = (ctypes.c_wchar_p, c_uint)
    system_directory.restype = c_uint
    path = ctypes.create_unicode_buffer(MAX_PATH)
    if not 0 < system_directory(path, len(path)) < len(path):
        raise ValueError("Could not locate the Windows system directory")
    driver = ctypes.WinDLL(os.path.join(path.value, "nvcuda.dll"), winmode=0x800)

    # CUDA 13.4's cuda.h maps cuDeviceGetUuid to the _v2 export.
    for function, args in (
        (driver.cuInit, (c_uint,)),
        (driver.cuDeviceGetCount, (POINTER(c_int),)),
        (driver.cuDeviceGet, (POINTER(c_int), c_int)),
        (driver.cuDeviceGetLuid, (POINTER(c_char), POINTER(c_uint), c_int)),
        (driver.cuDeviceGetUuid_v2, (POINTER(CUuuid), c_int)),
    ):
        function.argtypes = args
        function.restype = c_int
    return driver


def _devices(driver):
    count = c_int()
    if driver.cuInit(0) or driver.cuDeviceGetCount(byref(count)):
        raise ValueError("Could not enumerate CUDA devices")
    devices = {}
    for ordinal in range(count.value):
        device = c_int(-1)
        raw = (c_char * 8)()
        mask = c_uint()
        uuid = CUuuid()
        if (driver.cuDeviceGet(byref(device), ordinal) or device.value < 0
                or driver.cuDeviceGetLuid(raw, byref(mask), device)
                or driver.cuDeviceGetUuid_v2(byref(uuid), device)):
            raise ValueError("Could not read CUDA device identity")
        # Windows stores LowPart first. Both binary identifiers can contain NULs.
        adapter = int.from_bytes(raw, "little")
        gpu = UUID(bytes=bytes(uuid))
        if not adapter or mask.value.bit_count() != 1 or not gpu.int:
            raise ValueError("Invalid CUDA device identity")
        if (adapter, mask.value) in devices or gpu in devices.values():
            raise ValueError("Ambiguous CUDA device identity")
        devices[adapter, mask.value] = gpu
    return devices


def cuda_uuid(luid: int, node: int) -> str:
    """Resolve the unsigned 64-bit DXGI LUID and zero-based node before launching the server."""
    if type(luid) is not int or not 0 < luid < 2**64 or type(node) is not int or not 0 <= node < 32:
        raise ValueError("Invalid DXGI adapter LUID or node")
    # A caller's filter could hide a second match during cuInit.
    if "CUDA_VISIBLE_DEVICES" in os.environ:
        raise ValueError("Unset CUDA_VISIBLE_DEVICES before selecting a Windows adapter")
    try:
        match = _devices(_driver()).get((luid, 1 << node))
    except (AttributeError, OSError):
        raise ValueError("Windows CUDA driver or required entry point unavailable") from None
    if match is None:
        raise ValueError("Selected Windows adapter and node unavailable in CUDA")
    return f"GPU-{match}"
