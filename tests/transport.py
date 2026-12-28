"""Exercise real Linux agents over loopback without accessing either desktop."""
from base64 import b64decode
from contextlib import ExitStack
from pathlib import Path
from select import select
from shutil import copyfile
from socket import socket
from subprocess import PIPE, Popen, check_output, run
from tempfile import TemporaryDirectory

BIN = Path('target/debug/lanclip').resolve()
PNG = b64decode('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=')
TEXT = '中英文\r\n\tif x:\n    print("你好")'.encode()


def frame(kind, payload):
    """Encode the binary pipe protocol, including its big-endian length."""
    return bytes([kind]) + len(payload).to_bytes(4, 'big') + payload


def line(proc, expected):
    """A bounded wait makes a failed handshake observable instead of hanging CI."""
    assert select([proc.stderr], [], [], 6)[0], expected
    message = proc.stderr.readline()
    assert expected in message, message


def exchange(src, dst, data):
    """Split the header and verify that the receiver produces no echo."""
    src.stdin.write(data[:2])
    src.stdin.write(data[2:])
    assert select([dst.stdout], [], [], 3)[0]
    result = bytearray()
    while len(result) < len(data):
        chunk = dst.stdout.read(len(data) - len(result))
        assert chunk
        result.extend(chunk)
    assert result == data
    assert not select([src.stdout], [], [], 0.1)[0]


with TemporaryDirectory() as temp, ExitStack() as stack:
    a, b, outsider = [Path(temp, name) for name in ('a', 'b', 'outsider')]
    for folder in (a, b, outsider):
        folder.mkdir()
        check_output([BIN, 'init'], cwd=folder)
        assert run([BIN, 'init'], cwd=folder, stderr=PIPE).returncode != 0
    for src, dst in [(a, b), (b, a), (a, outsider)]:
        copyfile(src / 'device.der', dst / 'peer.der')
    with socket() as sock:
        sock.bind(('127.0.0.1', 0))
        addr = f'127.0.0.1:{sock.getsockname()[1]}'

    def launch(folder):
        """Ensure all subprocesses exit even when an assertion fails."""
        mode = 'listen' if folder == a else 'connect'
        proc = stack.enter_context(Popen([BIN, mode, addr], cwd=folder,
                                         stdin=PIPE, stdout=PIPE, stderr=PIPE, bufsize=0))
        stack.callback(proc.kill)
        return proc

    server = launch(a)
    bad = launch(outsider)
    line(server, b'connection failed')
    bad.kill()
    bad.wait()
    client = launch(b)
    for proc in (server, client):
        line(proc, b'paired connection established')
    for src, dst in [(server, client), (client, server)]:
        for data in (frame(1, TEXT), frame(1, TEXT), frame(2, PNG)):
            exchange(src, dst, data)
    client.kill()
    client.wait()
    line(server, b'disconnected')
    server.stdin.write(frame(1, b'offline'))
    client = launch(b)
    line(server, b'paired connection established')
    line(client, b'paired connection established')
    assert not select([client.stdout], [], [], 0.2)[0]
    exchange(server, client, frame(1, b'after reconnect'))
    client.stdin.write(b'\x01\x01\x00\x00\x01')
    assert client.wait(timeout=3) != 0
    assert b'invalid frame length' in client.stderr.read()
    print('PASS: mutual TLS, rejection, repeated text, PNG, reconnect, size limit')
