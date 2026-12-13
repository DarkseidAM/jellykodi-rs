"""Raw one-shot AF_UNIX IPC client for the jellykodi-rs daemon.

Protocol: one newline-delimited request per connection, one newline-terminated
JSON response, then close.  No retry here — retry is the shim's job.
"""

import json, socket

def ipc_send(socket_path: str, command: str, timeout: float = 30.0):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(timeout)
        s.connect(socket_path)
        s.sendall(command.encode("utf-8") + b"\n")
        chunks = []
        while True:
            part = s.recv(65536)
            if not part:
                break
            chunks.append(part)
            if b"\n" in part:
                break
    raw = b"".join(chunks).strip()
    return json.loads(raw.decode("utf-8")) if raw else {}
