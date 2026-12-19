"""Run the GD32 battery task and CFCP report callback in isolation."""
from pathlib import Path
import re
import struct
import sys

from unicorn import Uc, UcError, UC_ARCH_ARM, UC_MODE_MCLASS, UC_MODE_THUMB, UC_HOOK_CODE
from unicorn.arm_const import (UC_ARM_REG_SP, UC_ARM_REG_PC, UC_ARM_REG_LR,
                               UC_ARM_REG_R0, UC_ARM_REG_R1, UC_ARM_REG_R2)

STACK = 0x71000000


def load_gd32(records):
    cpu = Uc(UC_ARCH_ARM, UC_MODE_THUMB | UC_MODE_MCLASS)
    cpu.mem_map(STACK, 0x1000)
    cpu.reg_write(UC_ARM_REG_SP, STACK + 0x1000)
    cpu.mem_map(0x08010000, 0x55000)
    if len(records) == 0x55000 and not records.startswith(b'S0'):
        cpu.mem_write(0x08010000, records)
    else:
        for line in re.findall(rb'S3[0-9A-F]+', records):
            record = bytes.fromhex(line[2:].decode('ascii'))
            assert len(record) == record[0] + 1 and sum(record) & 255 == 255
            cpu.mem_write(int.from_bytes(record[1:5], 'big'), record[5:-1])
    cpu.mem_map(0x20000000, 0x10000)
    return cpu


class BatteryRange:
    buffer = STACK + 0x100
    sentinel = STACK + 0x200
    config = 0x2000e8bc

    def __init__(self, records):
        self.cpu = load_gd32(records)
        marker = b'CFMOTO_APP_CODE\0'
        if bytes(self.cpu.mem_read(0x0805c918, len(marker))) != marker:
            raise ValueError('GD32 application layout differs from the bench model')
        self.receive = None
        if (self.word(0x08053964) == 0x21709703
                and self.word(0x08011344) == self.word(0x0804ca84) == self.config + 4):
            self.receive = self.word(0x08053970)
        self.report = self.word(0x08053570)
        self.cpu.mem_write(0x200058ec, b'\x01')
        for address in (0x080206f0, 0x0802af30, 0x0803d850):
            self.cpu.hook_add(UC_HOOK_CODE, self.skip_board_io, begin=address, end=address)

    @staticmethod
    def skip_board_io(cpu, _address, _size, _data):
        cpu.reg_write(UC_ARM_REG_PC, cpu.reg_read(UC_ARM_REG_LR))

    def word(self, address):
        return int.from_bytes(self.cpu.mem_read(address, 4), 'little')

    def call(self, entry, *values):
        self.cpu.reg_write(UC_ARM_REG_LR, self.sentinel | 1)
        for register, value in zip((UC_ARM_REG_R0, UC_ARM_REG_R1, UC_ARM_REG_R2), values):
            self.cpu.reg_write(register, value)
        self.cpu.emu_start(entry | 1, self.sentinel, count=3000)
        if self.cpu.reg_read(UC_ARM_REG_PC) != self.sentinel:
            raise ValueError('GD32 routine did not return')
        return self.cpu.reg_read(UC_ARM_REG_R0)

    def configure(self, payload):
        if self.receive is not None:
            self.cpu.mem_write(self.buffer, payload)
            self.call(self.receive, self.buffer, len(payload), 0)

    def estimate(self, precise, soc, average, remaining):
        meter = bytearray(13)
        meter[0] = soc  # Half-percent units.
        meter[3:5] = b'\x13\x88'  # Zero current.
        meter[7] = 3  # 72 V.
        meter[9:11] = struct.pack('>H', 0x4000 | remaining)  # 23 Ah pack, remaining in 0.01 Ah.
        self.cpu.mem_write(self.buffer, bytes(meter))
        self.call(0x080191a4, self.buffer, len(meter), 0)
        # shortcut: The bench supplies the measured average until the GD32 trip integrator is emulated.
        self.cpu.mem_write(0x20007ee6, bytes([precise]))
        self.cpu.mem_write(0x20007b20, struct.pack('<I', average))
        self.cpu.mem_write(0x2000e498, struct.pack('<I', self.word(0x2000e498) + 11000))
        self.call(0x08041988)
        if self.call(self.report, self.buffer) != 24:
            raise ValueError('Unexpected GD32 range report size')
        return bytes(self.cpu.mem_read(self.word(self.buffer), 24))


if __name__ == '__main__':
    records = Path(sys.argv[1]).read_bytes()
    try:
        battery = BatteryRange(records)
        battery.configure(b'HB\0\0\0\0')
        normal, high, low = (
            int.from_bytes(battery.estimate(mode, 100, average, 1150)[8:12], 'little')
            for mode, average in [(0, 0), (1, 200), (1, 100)]
        )
        if not (0 < normal < 65535 and 0 < high < low < 65535):
            raise ValueError('GD32 probe did not produce both range modes')
    except (AssertionError, UcError, ValueError) as error:
        print(f'GD32 续航仿真探测失败，{error}', file=sys.stderr)
        sys.stdout.buffer.write(b'\x00')
        sys.exit(0)
    sys.stdout.buffer.write(b'\x01')
    sys.stdout.buffer.flush()
    # Each request carries the six CFCP setting bytes, SOC, mode, and average in 0.001 Ah/km.
    for request in iter(lambda: sys.stdin.buffer.read(10), b''):
        soc, precise, average = struct.unpack('<BBH', request[6:])
        battery.configure(request[:6])
        report = battery.estimate(precise, soc, average, soc * 2300 // 200)
        sys.stdout.buffer.write(report[8:12])
        sys.stdout.buffer.flush()
