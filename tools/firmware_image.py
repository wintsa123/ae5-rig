from pathlib import Path
import re
import subprocess
import sys

PROJECT = Path(__file__).resolve().parents[1]
RUNTIME = PROJECT / '.runtime'
DEBIAN = RUNTIME / 'debian' / 'usr'
PARTS = ('rootfs', 'spsdk', 'spapp')
MAX_IMAGE = 160 * 1024 * 1024
sys.path[:0] = [str(RUNTIME / 'python'), str(PROJECT / 'tools' / 'vendor' / 'ae5i_studio')]


def unpack(image, directory, version_expected=None, keep_squashfs=False, include_boot_logo=False,
           upgrade=False, previous=None):
    from firmware import Firmware, part_archive

    with image.open('rb') as stream:
        data = bytearray(stream.read(MAX_IMAGE + 1))
    if len(data) > MAX_IMAGE:
        raise ValueError('GEMINI 文件超过 160 MiB。')
    version = data[0x40:0x80].rstrip(b'\0')
    if version_expected is not None and version != version_expected:
        raise ValueError(f'固件版本须为 {version_expected.decode()}。')
    data[0x40:0x80] = b'SW.1.01.15'.ljust(64, b'\0')
    fw = Firmware(data)
    checks = fw.verify()
    if not checks['ok']:
        failed = [row['name'] for row in checks['checks'] if row['status'] == 'FAIL']
        raise ValueError('固件校验失败，' + ', '.join(failed))
    if directory is None:
        return version.decode('ascii')
    if upgrade:
        from uboot_update import UBoot
        prior = previous / 'gd32.bin' if previous else None
        board = UBoot(fw, prior.read_bytes() if prior and prior.exists() else None)
        board.install(image.parent)
        del board
    if 'GD32_APP' in fw.by_name:
        (directory / 'GD32_APP.srec').write_bytes(fw.payload('GD32_APP'))
    if include_boot_logo and 'anm_logo' in fw.by_name:
        archive = fw.payload('anm_logo')
        for entry in part_archive(archive):
            if entry['name'] == 'logo.mkv':
                start = entry['offset']
                (directory / 'boot-logo.mkv').write_bytes(archive[start:start + entry['size']])
                break
    filesystems = directory / 'filesystems'
    filesystems.mkdir()
    for name in PARTS:
        squashfs = directory / f'{name}.squashfs'
        squashfs.write_bytes(fw.payload(f'{name}.'))
        result = subprocess.run([DEBIAN / 'bin' / 'unsquashfs', '-no-progress', '-processors', '4',
                                 '-d', filesystems / name, squashfs], capture_output=True, text=True)
        if result.returncode:
            raise ValueError(f'解包 {name} 失败，{result.stderr.strip()}')
        if not keep_squashfs:
            squashfs.unlink()
    return version.decode('ascii')


if __name__ == '__main__':
    try:
        arguments = sys.argv[1:]
        directory = None if arguments[1] == '--verify-only' else Path(arguments[1])
        upgrade = arguments[2:3] == ['--upgrade']
        previous = Path(arguments[3]) if upgrade and len(arguments) > 3 else None
        print(unpack(Path(arguments[0]), directory, include_boot_logo=True,
                     upgrade=upgrade, previous=previous))
    except (OSError, ImportError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
