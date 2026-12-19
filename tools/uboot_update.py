"""SW15 U-Boot ARM script interpreter and virtual NAND / GD32 peripherals."""
import hashlib
import json
import struct
import zlib

from unicorn import Uc, UcError, UC_ARCH_ARM, UC_MODE_ARM, UC_HOOK_CODE
from unicorn.arm_const import (UC_ARM_REG_R0, UC_ARM_REG_R1, UC_ARM_REG_R2,
                               UC_ARM_REG_LR, UC_ARM_REG_SP, UC_ARM_REG_PC)

BASE = 0xf00040
STOP = 0x6000000
UBOOT_SHA = '42ba4133e88ce34794fccda69d5215b1fed55ece173a19095e337f7f7177188b'
FLASH = 0x08010000
SIZE = 0x55000
RAM = 0x2000f000
PART_SIZES = 'uboot2_1Menv_512Kenv_redund_512Kecos_4Mkernel_4608Krootfs._4608Kopt._512Kspsdk._48Mspapp._64Mnvm_16Mpq_256Ktcon_256Kiop_car_256Kruntime_cfg_1Mvi_256Kisp_logo_9728Kvendordata_256Kpat_logo_12032Kversion_info_256Kvd_restore_256Kanm_logo_1Manm_logo1_1Manm_logo2_1MFLASH_DRIVER_1MGD32_APP_1M'


def require(condition, message):
    if not condition:
        raise ValueError(message)


class GD32:
    """Model the programming endpoint at the CFCP UART frame boundary."""

    def __init__(self, previous):
        self.flash = bytearray(previous) if previous is not None else bytearray(b'\xff' * SIZE)
        require(len(self.flash) == SIZE, 'GD32 Flash 长度异常')
        self.ram = bytearray(4096)
        self.phase = 0
        self.verified = False
        self.erased = False
        self.start = self.cursor = self.end = 0
        self.pending = None
        self.written = {}
        self.erases = []
        self.packets = 0
        self.crc = 0
        self.skipped = []

    def send(self, frame):
        require(frame[:4] == b'\xfe\x5a\xaa\xa5' and frame[-3:] == b'\xa5\x55\x5a'
                and len(frame) == 16 + int.from_bytes(frame[10:12], 'little')
                and sum(frame[4:-3]) % 256 == 255, 'CFCP 帧长度或校验和错误')
        require(self.pending is None, 'CFCP 上次请求尚未应答')
        self.pending = self.request(frame[12:-4])

    def request(self, data):
        require(data and self.phase < 2, 'GD32 请求阶段异常')
        driver = self.phase == 0
        memory = self.ram if driver else self.flash
        base = RAM if driver else FLASH
        if data.startswith(b'\x34\x00\x44'):
            address, size = struct.unpack('>II', data[3:])
            require(base <= address < address + size <= base + len(memory) and self.cursor == self.end,
                    f'GD32 请求地址越界 {address:#x} + {size}')
            self.start = self.cursor = address
            self.end = address + size
            self.erased = driver
            self.sequence = 1
            return bytes.fromhex('744000004000')
        if data.startswith(bytes.fromhex('3101ff0044')):
            address, size = struct.unpack('>II', data[5:])
            require(not driver and not self.erased and address == self.start and address + size == self.end,
                    'GD32 擦除范围与请求不符')
            self.flash[address - FLASH:self.end - FLASH] = b'\xff' * size
            self.erases.append((address, size))
            self.erased = True
            return bytes.fromhex('7101ff0000')
        if data[0] == 0x36:
            address = int.from_bytes(data[4:8], 'big')
            chunk = data[8:]
            require(self.erased and data[1] == self.sequence
                    and address == self.cursor and address + len(chunk) <= self.end
                    and 0 < len(chunk) <= 256 and int.from_bytes(data[2:4], 'little') == len(chunk) + 4,
                    f'GD32 写入顺序或长度异常 {address:#x}')
            offset = address - base
            if not driver:
                require(memory[offset:offset + len(chunk)] == b'\xff' * len(chunk), 'GD32 未擦除')
            memory[offset:offset + len(chunk)] = chunk
            self.cursor += len(chunk)
            self.packets += 1
            self.sequence = (self.sequence + 1) & 255
            return bytes([0x76, data[1]])
        if data == b'\x37':
            require(self.erased and self.cursor == self.end, 'GD32 传输提前结束')
            self.erased = False
            self.crc = zlib.crc32(memory[self.start - base:self.end - base], self.crc)
            self.written[self.start] = self.end
            return b'\x77'
        if data.startswith(bytes.fromhex('31010202')):
            require(base in self.written and data[4:] == self.crc.to_bytes(4, 'big'),
                    'GD32 回读 CRC32 不一致')
            if driver:
                self.phase = 1
                self.crc = 0
            else:
                self.verified = True
            return bytes.fromhex('7101020200')
        if data == bytes.fromhex('3101ff01') and self.phase == 1 and self.verified:
            self.phase = 2
            return bytes.fromhex('7101ff0100')
        raise ValueError(f'未知 GD32 指令 {data[:8].hex()}')

    def verify(self, fw):
        require(self.phase == 2 and self.erases and self.pending is None, 'GD32 刷写阶段缺失')
        for name, base, memory in [('FLASH_DRIVER', RAM, self.ram), ('GD32_APP', FLASH, self.flash)]:
            total = 0
            for row in fw.payload(name).rstrip(b'\0').splitlines():
                if row[:2] != b'S3':
                    continue
                record = bytes.fromhex(row[2:].decode())
                address = int.from_bytes(record[1:5], 'big')
                offset = address - base
                chunk = record[5:-1]
                # SW15 emits no second download for the isolated factory trailer.
                # Never manufacture a write. Accept only the exact stock bytes here.
                if name == 'GD32_APP' and address == 0x08064930 and address not in self.written:
                    require(chunk == b'\x7f\x05' + b'\xff' * 14 and not self.skipped,
                            'GD32 未传输的尾记录发生变化')
                    self.skipped.append(hex(address))
                    continue
                require(offset >= 0 and memory[offset:offset + len(chunk)] == chunk,
                        f'{name} 回读不符 {address:#x}')
                total += len(chunk)
            actual = sum(end - start for start, end in self.written.items()
                         if base <= start < base + len(memory))
            require(total == actual > 0, f'{name} 实写长度异常 {actual}/{total}')


class UBoot:
    def __init__(self, fw, previous=None):
        self.fw = fw
        self.mcu = GD32(previous)
        self.env = dict(isp_if='nvm', isp_dev='0', isp_main_storage='nand',
                        isp_image_header_offset='400', isp_update_file_name='GEMINI_PACK.BIN',
                        isp_ram_addr='0x1000000', isp_ram_addr2='0x1400000', part_sizes=PART_SIZES)
        self.nand = {}
        self.errors = []
        self.warnings = []
        self.calls = 0
        self.lines = [0, 0]
        self.blocks = 0
        self.heap = 0x3000000
        self.allocations = {}
        self.cpu = Uc(UC_ARCH_ARM, UC_MODE_ARM)
        for address, size in [(0xf00000, 0x100000), (0x1000000, 0x600000),
                              (0x3000000, 0x1000000), (0x5000000, 0x100000), (STOP, 0x1000)]:
            self.cpu.mem_map(address, size)
        payload = fw.payload('uboot2')[64:64 + 532488]
        require(hashlib.sha256(payload).hexdigest() == UBOOT_SHA, '不支持此 U-Boot 机器码版本')
        self.cpu.mem_write(BASE, payload)
        self.cpu.mem_write(0x1500000, fw.data[0x420:0x4400])
        for addr in (0xf1a4a8, 0xf1ab70, 0xf1a278, 0xf19658, 0xf196d0, 0xf197a8,
                     0xf0ac50, 0xf19ce4, 0xf19c9c, 0xf33de8, 0xf3e7b4, 0xf312e0,
                     0xf3118c, 0xf32724, 0xf318d4, 0xf31e1c):
            self.cpu.hook_add(UC_HOOK_CODE, self.hook, begin=addr, end=addr)

    def allocate(self, size, old=0):
        if old and old + self.allocations[old] == self.heap:
            self.heap = old
        result = self.heap
        self.heap += (max(1, size) + 7) & ~7
        require(self.heap <= 0x4000000, 'U-Boot 堆空间不足')
        if old and result != old:
            self.cpu.mem_write(result, bytes(self.cpu.mem_read(old, min(size, self.allocations[old]))))
        self.allocations[result] = self.heap - result
        return result

    def string(self, pointer):
        return bytes(self.cpu.mem_read(pointer, 1024)).split(b'\0', 1)[0].decode('ascii', 'replace')

    def hook(self, cpu, address, size, user):
        if address == 0xf31e1c:
            pointer = int.from_bytes(cpu.mem_read(0xf97adc, 4), 'little')
            if cpu.mem_read(pointer, 1) == b'S':
                self.lines[self.mcu.phase] += 1
            return  # Observe the stock MOT reader without replacing it.
        a, b, c = [cpu.reg_read(r) for r in (UC_ARM_REG_R0, UC_ARM_REG_R1, UC_ARM_REG_R2)]
        result = 0
        if address == 0xf1a4a8:
            result = self.allocate(a)
        elif address == 0xf1ab70:
            result = self.allocate(b, a)
        elif address == 0xf19658:
            value = self.env.get(self.string(a))
            if value is not None:
                result = self.allocate(len(value) + 1)
                cpu.mem_write(result, value.encode() + b'\0')
        elif address == 0xf196d0:
            result = int(self.env[self.string(a)], 16)
        elif address == 0xf197a8:
            result = 1
        elif address == 0xf0ac50:
            args = [self.string(ptr) for ptr in struct.unpack(f'<{b}I', cpu.mem_read(c, b * 4))]
            if args[0] == 'update_mcu':
                return  # Original command lookup and handler.
            if args[0] == 'source':
                cpu.reg_write(UC_ARM_REG_R0, int(args[1], 16))
                cpu.reg_write(UC_ARM_REG_PC, 0xf0f074)
                return
            result = self.command(*args)
        elif address == 0xf318d4:
            self.calls += 1
            return
        elif address in (0xf33de8, 0xf19c9c, 0xf19ce4):
            message = self.string(a)
            if message.strip() == 'protocal ota state is error <1>:%d.' and b == 4:
                self.warnings.append('SW15 状态 4，未发起下一段下载')
            elif 'error' in message.lower() or 'fail' in message.lower() or 'Bad ' in message:
                self.errors.append(message.removeprefix('[CFCP] %s.L%d ').strip())
        elif address == 0xf3118c:
            self.mcu.send(bytes(cpu.mem_read(b, c)))
        elif address == 0xf32724:
            # Deliver the peripheral response to U-Boot's original ACK state machine.
            ack = self.mcu.pending
            require(ack is not None, 'GD32 缺少应答')
            self.mcu.pending = None
            cpu.mem_write(0x15f0000, ack)
            cpu.reg_write(UC_ARM_REG_R0, 0x15f0000)
            cpu.reg_write(UC_ARM_REG_R1, len(ack))
            cpu.reg_write(UC_ARM_REG_R2, a)
            cpu.reg_write(UC_ARM_REG_PC, 0xf31e98)
            return
        cpu.reg_write(UC_ARM_REG_R0, result)
        cpu.reg_write(UC_ARM_REG_PC, cpu.reg_read(UC_ARM_REG_LR))

    def command(self, cmd, *args):
        if cmd == 'setenv':
            self.env[args[0]] = ' '.join(args[1:])
        elif cmd == 'setexpr':
            name, left, op, right = args
            require(op == '+', '不支持的 setexpr')
            self.env[name] = format(int(left, 16) + int(right, 16), 'x')
        elif cmd == 'test':
            left, op, right = args
            require(op == '=', '不支持的 test')
            return int(left != right)
        elif cmd == 'fatload':
            _, _, target, _, length, offset = args
            start, size = int(offset, 16), int(length, 16)
            require(start + size <= len(self.fw.data), 'fatload 越界')
            self.cpu.mem_write(int(target, 16), self.fw.data[start:start + size])
        elif cmd == 'nand':
            self.storage(*args)
        elif cmd == 'mw.b':
            require(0 <= int(args[2], 16) <= 0x200000, 'mw.b 长度越界')
            self.cpu.mem_write(int(args[0], 16), bytes([int(args[1], 16)]) * int(args[2], 16))
        elif cmd == 'md5sum':
            data = self.cpu.mem_read(int(args[0], 16), int(args[1], 16))
            self.env[args[2]] = hashlib.md5(data).hexdigest()
            self.blocks += 1
        elif cmd not in ('echo', 'printenv', 'ispsp', 'md.b', 'fatinfo', 'fatls'):
            raise ValueError(f'U-Boot 命令异常 {cmd} {args} {self.errors[:2]}')
        return 0

    def storage(self, action, *args):
        if action == 'erase.part':
            name = args[0]
            self.nand[name] = bytearray(b'\xff' * self.fw.by_name[name]['length'])
            return
        ram, target, length = args
        op = action.split('.')[0]
        require(op in ('read', 'write'), f'不支持 NAND {action}')
        if target in self.nand:
            self.partition = target
            offset = 0
        else:
            offset = int(target, 16)
        memory = self.nand[self.partition]
        end = offset + int(length, 16)
        require(end <= len(memory), f'NAND 越界 {self.partition}')
        if op == 'write':
            memory[offset:end] = self.cpu.mem_read(int(ram, 16), end - offset)
        else:
            self.cpu.mem_write(int(ram, 16), bytes(memory[offset:end]))
        self.env[f'isp_addr_nand_{op}_next'] = hex(end)

    def run(self):
        cpu = self.cpu
        cpu.reg_write(UC_ARM_REG_SP, 0x50ff000)
        # Hush initialization, then source the actual init uImage. Its fatload
        # and source commands select the main script inside this package.
        for entry in (0xf0cd3c, 0xf0f074):
            cpu.reg_write(UC_ARM_REG_LR, STOP)
            cpu.reg_write(UC_ARM_REG_R0, 0x1500000)
            try:
                cpu.emu_start(entry, STOP, timeout=90000000, count=350000000)
            except UcError as error:
                raise ValueError(f'U-Boot PC={cpu.reg_read(UC_ARM_REG_PC):#x} LR={cpu.reg_read(UC_ARM_REG_LR):#x} {error}') from error
            require(cpu.reg_read(UC_ARM_REG_PC) == STOP, f'U-Boot 超时 {cpu.reg_read(UC_ARM_REG_PC):#x}')
        stage = ['FLASH_DRIVER', 'GD32_APP', '完成'][self.mcu.phase]
        if self.errors:
            line = self.lines[self.mcu.phase] if self.mcu.phase < 2 else None
            location = f'{stage} 第 {line} 行' if line else stage
            raise ValueError(f'U-Boot update_mcu {location} 失败，{" / ".join(self.errors[:3])}，'
                             f'完成标记={self.env.get("isp_all_or_update_done")}')
        require(cpu.reg_read(UC_ARM_REG_R0) == 0 and self.calls == 1 and
                self.env.get('isp_all_or_update_done') == '0x01', '原厂升级脚本未完成')
        require(self.blocks == len(self.fw.blocks), 'NAND 回读块数错误')
        for part in self.fw.parts:
            name = part['name']
            if name not in ('FLASH_DRIVER', 'GD32_APP'):
                require(self.nand.get(name) == self.fw.payload(name), f'NAND 回读失败 {name}')
        self.mcu.verify(self.fw)
        require(len(self.warnings) == len(self.mcu.skipped), 'GD32 分段传输状态异常')
        return self.mcu.flash

    def install(self, slot):
        flash = self.run()
        output = slot / 'gd32.bin'
        output.write_bytes(flash)
        require(output.read_bytes() == flash, '虚拟 GD32 Flash 文件回读失败')
        report = dict(uboot_sha256=UBOOT_SHA, nand_blocks=self.blocks, update_mcu=self.calls,
                      completion=self.env['isp_all_or_update_done'], packets=self.mcu.packets,
                      mot_lines=dict(zip(('FLASH_DRIVER', 'GD32_APP'), self.lines)),
                      erased=self.mcu.erases, written=self.mcu.written, skipped=self.mcu.skipped,
                      warnings=self.warnings, gd32_sha256=hashlib.sha256(flash).hexdigest())
        (slot / 'uboot-update.json').write_text(json.dumps(report, ensure_ascii=False, indent=2))
