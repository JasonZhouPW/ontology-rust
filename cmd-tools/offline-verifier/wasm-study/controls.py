"""Small, well-formed WASM 1.0 modules testing Ontology deployment policy."""
def uint(n):
    out = bytearray()
    while n >= 128:
        out.append(128 | (n & 127))
        n >>= 7
    out.append(n)
    return bytes(out)


def blob(raw):
    return uint(len(raw)) + raw


def vector(entries):
    return uint(len(entries)) + b"".join(entries)


def function_type(params=b"", results=b""):
    return b"\x60" + blob(params) + blob(results)


def module(*, entry="invoke", extra=False, params=b"", results=b"", body=b"",
           start=False, host=None, host_results=b"\x7e", memory_export=False):
    chunks = [b"\0asm\x01\0\0\0"]

    def section(tag, content):
        chunks.append(bytes([tag]) + blob(content))

    types = [function_type(params, results)]
    if host:
        types.append(function_type(results=host_results))
    section(1, vector(types))
    if host:
        namespace, name = host
        section(2, vector([blob(namespace.encode()) + blob(name.encode()) + b"\0\1"]))
    section(3, vector([b"\0"]))
    if memory_export:
        section(5, vector([b"\0\1"]))
    idx = int(bool(host))
    exports = [] if entry is None else [blob(entry.encode()) + (b"\2\0" if memory_export else b"\0" + uint(idx))]
    if extra:
        exports.append(blob(b"another") + b"\0" + uint(idx))
    section(7, vector(exports))
    if start:
        section(8, uint(idx))
    section(10, vector([blob(b"\0" + body + b"\x0b")]))
    return b"".join(chunks)


def cases():
    timestamp = ("env", "ontio_timestamp")
    return {
        "empty_invoke": (True, module()),
        "valid_env_import": (True, module(host=timestamp, body=b"\x10\0\x1a")),
        "no_export": (False, module(entry=None)),
        "wrong_export_name": (False, module(entry="main")),
        "extra_export": (False, module(extra=True)),
        "memory_export": (False, module(memory_export=True)),
        "start_function": (False, module(start=True)),
        "invoke_parameter": (False, module(params=b"\x7f")),
        "invoke_result": (False, module(results=b"\x7f", body=b"\x41\0")),
        "other_import_namespace": (False, module(host=("other", timestamp[1]))),
        "unknown_env_function": (False, module(host=("env", "absent"))),
        "wrong_env_signature": (False, module(host=timestamp, host_results=b"\x7f")),
        "floating_point": (False, module(body=b"\x43\0\0\0\0\x1a")),
    }
