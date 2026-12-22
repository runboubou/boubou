"""Win32 file locks and embedded Authenticode verification. Windows only."""

import ctypes as C
import msvcrt
import os
import uuid
from contextlib import contextmanager
from ctypes.wintypes import BOOL, DWORD, FILETIME, HANDLE, LONG, LPCWSTR, LPWSTR
from datetime import datetime, timedelta
from hashlib import sha256
from pathlib import Path

PTR = C.c_void_p
SYSTEM32 = 0x800  # LOAD_LIBRARY_SEARCH_SYSTEM32
kernel = C.WinDLL("kernel32", use_last_error=True, winmode=SYSTEM32)
trust = C.WinDLL("wintrust", use_last_error=True, winmode=SYSTEM32)
crypt = C.WinDLL("crypt32", use_last_error=True, winmode=SYSTEM32)


class GUID(C.Structure):
    _fields_ = [("data1", DWORD), ("data2", C.c_ushort), ("data3", C.c_ushort), ("data4", C.c_ubyte * 8)]


AUTHENTICODE = GUID.from_buffer_copy(uuid.UUID("00aac56b-cd44-11d0-8cc2-00c04fc295ee").bytes_le)


class WINTRUST_FILE_INFO(C.Structure):
    _fields_ = [("cbStruct", DWORD), ("pcwszFilePath", LPCWSTR), ("hFile", HANDLE), ("pgKnownSubject", PTR)]


class WINTRUST_SIGNATURE_SETTINGS(C.Structure):
    _fields_ = [("cbStruct", DWORD), ("dwIndex", DWORD), ("dwFlags", DWORD),
                ("cSecondarySigs", DWORD), ("dwVerifiedSigIndex", DWORD), ("pCryptoPolicy", PTR)]


class WINTRUST_DATA(C.Structure):
    _fields_ = [("cbStruct", DWORD), ("pPolicyCallbackData", PTR), ("pSIPClientData", PTR),
                ("dwUIChoice", DWORD), ("fdwRevocationChecks", DWORD), ("dwUnionChoice", DWORD),
                ("pFile", C.POINTER(WINTRUST_FILE_INFO)), ("dwStateAction", DWORD), ("hWVTStateData", HANDLE),
                ("pwszURLReference", LPCWSTR), ("dwProvFlags", DWORD), ("dwUIContext", DWORD),
                ("pSignatureSettings", C.POINTER(WINTRUST_SIGNATURE_SETTINGS))]


class CRYPT_PROVIDER_SGNR(C.Structure):
    _fields_ = [("cbStruct", DWORD), ("sftVerifyAsOf", FILETIME), ("csCertChain", DWORD),
                ("pasCertChain", PTR), ("dwSignerType", DWORD), ("psSigner", PTR), ("dwError", DWORD),
                ("csCounterSigners", DWORD), ("pasCounterSigners", PTR), ("pChainContext", PTR)]


class CERT_CONTEXT(C.Structure):
    _fields_ = [("dwCertEncodingType", DWORD), ("pbCertEncoded", PTR), ("cbCertEncoded", DWORD),
                ("pCertInfo", PTR), ("hCertStore", HANDLE)]


class CRYPT_PROVIDER_CERT(C.Structure):
    # Only the prefix is used, via WTHelperGetProvCertFromChain (not array indexing).
    _fields_ = [("cbStruct", DWORD), ("pCert", C.POINTER(CERT_CONTEXT))]


class CERT_ENHKEY_USAGE(C.Structure):
    _fields_ = [("cUsageIdentifier", DWORD), ("rgpszUsageIdentifier", C.POINTER(C.c_char_p))]


class CERT_CHAIN_POLICY_PARA(C.Structure):
    _fields_ = [("cbSize", DWORD), ("dwFlags", DWORD), ("pvExtraPolicyPara", PTR)]


class CERT_CHAIN_POLICY_STATUS(C.Structure):
    _fields_ = [("cbSize", DWORD), ("dwError", DWORD), ("lChainIndex", LONG),
                ("lElementIndex", LONG), ("pvExtraPolicyStatus", PTR)]


class BY_HANDLE_FILE_INFORMATION(C.Structure):
    _fields_ = [("dwFileAttributes", DWORD), ("ftCreationTime", FILETIME), ("ftLastAccessTime", FILETIME),
                ("ftLastWriteTime", FILETIME), ("dwVolumeSerialNumber", DWORD), ("nFileSizeHigh", DWORD),
                ("nFileSizeLow", DWORD), ("nNumberOfLinks", DWORD), ("nFileIndexHigh", DWORD),
                ("nFileIndexLow", DWORD)]


def bind(dll, name, result, *args):
    function = getattr(dll, name)
    function.restype = result
    function.argtypes = args
    return function


create = bind(kernel, "CreateFileW", HANDLE, LPCWSTR, DWORD, DWORD, PTR, DWORD, DWORD, HANDLE)
close = bind(kernel, "CloseHandle", BOOL, HANDLE)
set_file_info = bind(kernel, "SetFileInformationByHandle", BOOL, HANDLE, C.c_int, PTR, DWORD)
file_info = bind(kernel, "GetFileInformationByHandle", BOOL, HANDLE, C.POINTER(BY_HANDLE_FILE_INFORMATION))
final_path = bind(kernel, "GetFinalPathNameByHandleW", DWORD, HANDLE, LPWSTR, DWORD, DWORD)
verify_trust = bind(trust, "WinVerifyTrust", LONG, HANDLE, C.POINTER(GUID), C.POINTER(WINTRUST_DATA))
provider_data = bind(trust, "WTHelperProvDataFromStateData", PTR, HANDLE)
get_signer = bind(trust, "WTHelperGetProvSignerFromChain", C.POINTER(CRYPT_PROVIDER_SGNR), PTR, DWORD, BOOL, DWORD)
get_cert = bind(trust, "WTHelperGetProvCertFromChain", C.POINTER(CRYPT_PROVIDER_CERT), C.POINTER(CRYPT_PROVIDER_SGNR), DWORD)
get_name = bind(crypt, "CertGetNameStringW", DWORD, C.POINTER(CERT_CONTEXT), DWORD, DWORD, PTR, LPWSTR, DWORD)
get_eku = bind(crypt, "CertGetEnhancedKeyUsage", BOOL, C.POINTER(CERT_CONTEXT), DWORD, PTR, C.POINTER(DWORD))
chain_policy = bind(crypt, "CertVerifyCertificateChainPolicy", BOOL, PTR, PTR,
                    C.POINTER(CERT_CHAIN_POLICY_PARA), C.POINTER(CERT_CHAIN_POLICY_STATUS))

FILE_SHARE_READ = 1
FILE_SHARE_WRITE = 2
FILE_LIST_DIRECTORY = 1
GENERIC_READ = 0x80000000
GENERIC_WRITE = 0x40000000
DELETE = 0x00010000
CREATE_NEW = 1
OPEN_EXISTING = 3
FILE_FLAG_OPEN_REPARSE_POINT = 0x00200000
FILE_FLAG_BACKUP_SEMANTICS = 0x02000000
FILE_ATTRIBUTE_DIRECTORY = 0x10
FILE_ATTRIBUTE_REPARSE_POINT = 0x400
INVALID_HANDLE_VALUE = PTR(-1).value
WSS_VERIFY_SPECIFIC = 1
WSS_GET_SECONDARY_SIG_COUNT = 2
WTD_UI_NONE = 2
WTD_REVOKE_WHOLECHAIN = 1
WTD_CHOICE_FILE = 1
WTD_STATEACTION_VERIFY = 1
WTD_STATEACTION_CLOSE = 2
WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT = 0x80
WTD_DISABLE_MD2_MD4 = 0x2000
CERT_CHAIN_POLICY_AUTHENTICODE_TS = 3
CERT_NAME_RDN_TYPE = 2
CERT_X500_REVERSE = 3 | 0x02000000  # CERT_X500_NAME_STR | CERT_NAME_STR_REVERSE_FLAG
CERT_FIND_EXT_ONLY_ENHKEY_USAGE_FLAG = 2


def open_handle(path, access, sharing, flags):
    handle = create(str(path), access, sharing, None, OPEN_EXISTING, flags | FILE_FLAG_OPEN_REPARSE_POINT, None)
    if handle == INVALID_HANDLE_VALUE:
        raise OSError(f"Cannot lock {path}: {C.WinError(C.get_last_error())}")
    return handle


def metadata(handle, directory=False):
    info = BY_HANDLE_FILE_INFORMATION()
    if not file_info(handle, C.byref(info)):
        raise C.WinError(C.get_last_error())
    attrs = info.dwFileAttributes
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT or bool(attrs & FILE_ATTRIBUTE_DIRECTORY) != directory:
        raise ValueError("unexpected file type or reparse point")
    if not directory and info.nNumberOfLinks != 1:
        raise ValueError("hard-linked file")
    return info


@contextmanager
def locked_directory(path):
    # Keep directory names stable without denying access to children.
    handle = open_handle(path, FILE_LIST_DIRECTORY, FILE_SHARE_READ | FILE_SHARE_WRITE, FILE_FLAG_BACKUP_SEMANTICS)
    try:
        metadata(handle, directory=True)
        size = final_path(handle, None, 0, 0)
        if not size:
            raise C.WinError(C.get_last_error())
        buf = C.create_unicode_buffer(size)
        length = final_path(handle, buf, size, 0)
        if length != size - 1 or not buf.value.startswith("\\\\?\\"):
            raise ValueError(f"cannot resolve locked directory: {path}")
        yield Path(buf.value[4:])
    finally:
        close(handle)


def file_size(handle):
    info = metadata(handle)
    return (info.nFileSizeHigh << 32) | info.nFileSizeLow


@contextmanager
def locked_file(path):
    handle = open_handle(path, GENERIC_READ, FILE_SHARE_READ, 0)
    try:
        size = file_size(handle)
        fd = msvcrt.open_osfhandle(handle, os.O_RDONLY | os.O_BINARY)
    except BaseException:
        close(handle)
        raise
    # The descriptor owns the handle. Unbuffered, because WinTrust also seeks it.
    with os.fdopen(fd, "rb", buffering=0) as stream:
        yield handle, stream, size


class FILE_RENAME_INFO(C.Structure):
    _fields_ = [("ReplaceIfExists", C.c_ubyte), ("RootDirectory", HANDLE),
                ("FileNameLength", DWORD), ("FileName", C.c_wchar * 1)]


def rename_file(handle, output):
    name = str(output).encode("utf-16-le")
    offset = FILE_RENAME_INFO.FileName.offset
    # Win32 consumes a NUL-terminated path; FileNameLength excludes the NUL.
    buffer = C.create_string_buffer(max(C.sizeof(FILE_RENAME_INFO), offset + len(name) + 2))
    info = C.cast(buffer, C.POINTER(FILE_RENAME_INFO)).contents
    info.ReplaceIfExists = 0
    info.RootDirectory = None
    info.FileNameLength = len(name)
    C.memmove(C.addressof(buffer) + offset, name, len(name))
    if not set_file_info(handle, 3, buffer, len(buffer)):  # FileRenameInfo
        raise C.WinError(C.get_last_error())


@contextmanager
def inventory_file(directory):
    path = directory / f".signature-inventory-{uuid.uuid4().hex}.tmp"
    handle = create(str(path), GENERIC_READ | GENERIC_WRITE | DELETE, FILE_SHARE_READ,
                    None, CREATE_NEW, FILE_FLAG_OPEN_REPARSE_POINT, None)
    if handle == INVALID_HANDLE_VALUE:
        raise C.WinError(C.get_last_error())
    try:
        fd = msvcrt.open_osfhandle(handle, os.O_RDWR | os.O_BINARY)
    except BaseException:
        disposition = BOOL(True)
        set_file_info(handle, 4, C.byref(disposition), C.sizeof(disposition))
        close(handle)
        raise
    with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as stream:
        try:
            yield handle, stream
        except BaseException:
            disposition = BOOL(True)
            if not set_file_info(handle, 4, C.byref(disposition), C.sizeof(disposition)):
                raise C.WinError(C.get_last_error())
            raise


def certificate(signer, index):
    value = get_cert(signer, index)
    if not value or not value.contents.pCert:
        raise ValueError("verified chain certificate missing")
    return value.contents.pCert


def cert_digest(cert):
    value = cert.contents
    return sha256(C.string_at(value.pbCertEncoded, value.cbCertEncoded)).hexdigest()


def identity(signer):
    leaf = certificate(signer, 0)
    fmt = DWORD(CERT_X500_REVERSE)
    size = get_name(leaf, CERT_NAME_RDN_TYPE, 0, C.byref(fmt), None, 0)
    if size <= 1:
        raise ValueError("verified certificate has no publisher name")
    name = C.create_unicode_buffer(size)
    if get_name(leaf, CERT_NAME_RDN_TYPE, 0, C.byref(fmt), name, size) != size or len(name.value) != size - 1:
        raise ValueError("cannot read exact publisher name")
    return {"publisher": name.value, "leaf_sha256": cert_digest(leaf),
            "issuer_sha256": cert_digest(certificate(signer, 1))}


def ekus(signer):
    leaf = certificate(signer, 0)
    size = DWORD()
    flag = CERT_FIND_EXT_ONLY_ENHKEY_USAGE_FLAG
    if not get_eku(leaf, flag, None, C.byref(size)):
        raise C.WinError(C.get_last_error())
    buf = C.create_string_buffer(size.value)
    if not get_eku(leaf, flag, buf, C.byref(size)):
        raise C.WinError(C.get_last_error())
    usage = CERT_ENHKEY_USAGE.from_buffer(buf)
    if not usage.cUsageIdentifier:
        return []
    return [oid.decode("ascii") for oid in usage.rgpszUsageIdentifier[:usage.cUsageIdentifier]]


def checked_signer(signer, label):
    if not signer:
        raise ValueError(f"missing {label}")
    value = signer.contents
    if value.dwError or not value.pChainContext or value.csCertChain < 2:
        raise ValueError(f"unverified {label} (0x{value.dwError:08x})")
    return value


def timestamp(counter, when):
    value = checked_signer(counter, "timestamp countersigner")
    params = CERT_CHAIN_POLICY_PARA(C.sizeof(CERT_CHAIN_POLICY_PARA))
    status = CERT_CHAIN_POLICY_STATUS(C.sizeof(CERT_CHAIN_POLICY_STATUS))
    if not chain_policy(CERT_CHAIN_POLICY_AUTHENTICODE_TS, value.pChainContext, C.byref(params), C.byref(status)):
        raise C.WinError(C.get_last_error())
    if status.dwError:
        raise ValueError(f"Authenticode timestamp chain policy failed (0x{status.dwError:08x})")
    # WinTrust's verified signing time, not an unauthenticated signingTime attribute.
    ticks = (when.dwHighDateTime << 32) | when.dwLowDateTime
    if not ticks:
        raise ValueError("missing verified timestamp time")
    seconds, fraction = divmod(ticks, 10_000_000)
    utc = datetime(1601, 1, 1) + timedelta(seconds=seconds)
    return {**identity(counter), "utc": f"{utc.isoformat()}.{fraction:07d}Z", "policy": "authenticode-timestamp"}


def verify_signatures(path, handle, expected):
    """Verify the primary and every nested signature against ordered reviewed identities."""
    file = WINTRUST_FILE_INFO(C.sizeof(WINTRUST_FILE_INFO), str(path), handle)
    signatures = []
    for index, policy in enumerate(expected):
        try:
            flags = WSS_VERIFY_SPECIFIC | (0 if index else WSS_GET_SECONDARY_SIG_COUNT)
            settings = WINTRUST_SIGNATURE_SETTINGS(C.sizeof(WINTRUST_SIGNATURE_SETTINGS), index, flags)
            data = WINTRUST_DATA(cbStruct=C.sizeof(WINTRUST_DATA), dwUIChoice=WTD_UI_NONE,
                                 fdwRevocationChecks=WTD_REVOKE_WHOLECHAIN, dwUnionChoice=WTD_CHOICE_FILE,
                                 pFile=C.pointer(file), dwStateAction=WTD_STATEACTION_VERIFY,
                                 dwProvFlags=WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT | WTD_DISABLE_MD2_MD4,
                                 pSignatureSettings=C.pointer(settings))
            try:
                status = verify_trust(INVALID_HANDLE_VALUE, C.byref(AUTHENTICODE), C.byref(data))
                if status != 0:
                    raise ValueError(f"WinVerifyTrust failed (0x{status & 0xffffffff:08x})")
                if settings.dwVerifiedSigIndex != index:
                    raise ValueError(f"WinTrust verified unexpected signature index {settings.dwVerifiedSigIndex}")
                if index == 0 and settings.cSecondarySigs + 1 != len(expected):
                    raise ValueError(f"signature count mismatch: expected {len(expected)}, found {settings.cSecondarySigs + 1}")
                provider = provider_data(data.hWVTStateData)
                if not provider:
                    raise ValueError("missing WinTrust provider state")
                signer = get_signer(provider, 0, False, 0)
                state = checked_signer(signer, "signer")
                if get_signer(provider, 1, False, 0):
                    raise ValueError("ambiguous signer for selected signature")
                # A trusted chain is complete, so its last certificate is the root.
                root = cert_digest(certificate(signer, state.csCertChain - 1))
                actual = {**identity(signer), "root_sha256": root}
                eku = policy["eku"]
                usages = ekus(signer)
                if eku not in usages or any(actual[key] != policy[key] for key in policy.keys() - {"eku"}):
                    raise ValueError(f"signer identity mismatch: {actual['publisher']}, issuer {actual['issuer_sha256']}, "
                                     f"root {root}, EKUs {', '.join(usages)}")
                if state.csCounterSigners != 1:
                    raise ValueError(f"expected one verified timestamp, found {state.csCounterSigners}")
                counter = get_signer(provider, 0, True, 0)
                signatures.append({"index": index, "signer": {**actual, "eku": eku},
                                   "timestamp": timestamp(counter, state.sftVerifyAsOf)})
            finally:
                data.dwStateAction = WTD_STATEACTION_CLOSE
                status = verify_trust(INVALID_HANDLE_VALUE, C.byref(AUTHENTICODE), C.byref(data))
            if status != 0:
                raise ValueError(f"WinTrust state close failed (0x{status & 0xffffffff:08x})")
        except (ValueError, OSError, OverflowError) as error:
            raise ValueError(f"signature {index}: {error}") from error
    return signatures
