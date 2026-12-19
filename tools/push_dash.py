#!/usr/bin/env python3
"""通过虚拟仪表的 TCP 10950 发送手机 OTA，并重连读取装机版本。"""
import argparse
import hashlib
import json
from pathlib import Path
import re
import socket
import struct
import sys
import tempfile
import time
import zipfile

PORT = 10950
HEADER = struct.Struct('>BBII')
MAX_FILE = 160 * 1024 * 1024


def send(sock, control, command, body=b''):
    sock.sendall(HEADER.pack(1, control, command, len(body)) + body)


def reply(stream, command):
    try:
        return read_reply(stream, command)
    except OSError as error:
        raise ValueError(f'等待仪表回执 0x{command:08x} 失败，{error}') from error


def read_reply(stream, command):
    header = stream.read(HEADER.size)
    if len(header) != HEADER.size:
        raise ValueError('仪表连接在回复前断开')
    version, control, received, size = HEADER.unpack(header)
    if (version, control, received) != (1, 2, command) or not 0 < size <= 65536:
        raise ValueError(f'仪表回执无效，预期 0x{command:08x}，收到 0x{received:08x}')
    message = json.loads(stream.read(size))
    if message.get('code') != '1':
        raise ValueError(f'仪表拒绝 0x{command:08x}，{message}')
    return message


def version_from_bin(firmware):
    header = firmware.read(128)
    version = header[0x40:].split(b'\0', 1)[0].decode('ascii')
    if not header.startswith(b'GEMINI') or not re.fullmatch(r'[A-Za-z0-9._-]{1,64}', version):
        raise ValueError('固件不是有效的 GEMINI BIN')
    return version


def query(address):
    with socket.create_connection(address, timeout=5) as sock, sock.makefile('rb') as stream:
        send(sock, 1, 0x10000011)
        version = reply(stream, 0x80000011)['versionCode'].removesuffix('AE5I')
        if not re.fullmatch(r'[A-Za-z0-9._-]{1,64}', version):
            raise ValueError('仪表未返回装机版本')
        return version


def push(address, path):
    if not 128 <= path.stat().st_size <= MAX_FILE:
        raise ValueError('GEMINI BIN 体积无效')
    with path.open('rb') as firmware:
        version = version_from_bin(firmware)
    with tempfile.TemporaryFile() as package:
        # The original receiver unzips update.zip and verifies GEMINI_PACK.BIN on flash.
        with zipfile.ZipFile(package, 'w', compression=zipfile.ZIP_STORED) as archive:
            archive.write(path, 'GEMINI_PACK.BIN')
        length = package.tell()
        package.seek(0)
        digest = hashlib.file_digest(package, 'md5').hexdigest()
        package.seek(0)
        metadata = json.dumps(dict(fileName='update.zip', version=version, md5=digest,
                                   fileSize=length, vehicleType='AE5I')).encode()
        with socket.create_connection(address, timeout=15) as sock, sock.makefile('rb') as stream:
            send(sock, 1, 0x10000001, metadata)
            reply(stream, 0x80000001)
            send(sock, 1, 0x10000002)
            reply(stream, 0x80000002)
            for chunk in iter(lambda: package.read(65536), b''):
                send(sock, 0, 0x10000005, chunk)
            send(sock, 1, 0x10000003)
            reply(stream, 0x80000003)
            sock.settimeout(60)
            reply(stream, 0x10000004)
            send(sock, 2, 0x80000004)
            time.sleep(2.5)
    print(f'仪表已校验 {version}，已发送安装确认', flush=True)
    return version


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('image', nargs='?', type=Path)
    parser.add_argument('--info', action='store_true', help='读取当前装机版本')
    parser.add_argument('--send-only', action='store_true', help='台架内部使用，由台架等待刷写与启动结果')
    parser.add_argument('--host', default='127.0.0.1')
    parser.add_argument('--port', type=int, default=PORT)
    args = parser.parse_args()
    if args.info == (args.image is not None):
        parser.error('指定一个 BIN 或使用 --info')
    address = (args.host, args.port)
    if args.info:
        print(f'AE5I {query(address)}')
        return
    target = push(address, args.image)
    if args.send_only:
        return
    deadline = time.monotonic() + 90
    current = None
    while time.monotonic() < deadline:
        time.sleep(1)
        try:
            current = query(address)
        except (OSError, ValueError):
            continue
        if current == target:
            print(f'AE5I {current}')
            return
    raise ValueError(f'重启后未回读到 {target}，最后一次装机版本为 {current or "未知"}')


if __name__ == '__main__':
    try:
        main()
    except (OSError, ValueError, KeyError) as error:
        sys.exit(str(error))
