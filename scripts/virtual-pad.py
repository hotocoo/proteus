#!/usr/bin/env python3
"""A game controller that is not there: Linux sees a USB Xbox 360 pad whose A button is pressed
and let go again and again, until this program is stopped, which unplugs it. For tests.
Needs write access to /dev/uinput."""
import fcntl
import struct
import time

# <linux/uinput.h>
UI_DEV_CREATE, UI_SET_EVBIT, UI_SET_KEYBIT, UI_SET_ABSBIT = 0x5501, 0x40045564, 0x40045565, 0x40045567
# <linux/input-event-codes.h>
EV_SYN, EV_KEY, EV_ABS = 0, 1, 3
BUS_USB = 3
BTN_A = 0x130
BUTTONS = [BTN_A, 0x131, 0x133, 0x134, 0x136, 0x137, 0x13A, 0x13B, 0x13C, 0x13D, 0x13E]
STICK, TRIGGER, HAT = (-32768, 32767), (0, 255), (-1, 1)
AXES = {0: STICK, 1: STICK, 2: TRIGGER, 3: STICK, 4: STICK, 5: TRIGGER, 0x10: HAT, 0x11: HAT}
ABS_CNT = 64
NAME, VENDOR, PRODUCT, VERSION = b"Microsoft X-Box 360 pad", 0x045E, 0x028E, 0x0114
PRESS_SECONDS = 0.5

with open("/dev/uinput", "wb", buffering=0) as pad:
    for kind in (EV_KEY, EV_ABS):
        fcntl.ioctl(pad, UI_SET_EVBIT, kind)
    for button in BUTTONS:
        fcntl.ioctl(pad, UI_SET_KEYBIT, button)
    for axis in AXES:
        fcntl.ioctl(pad, UI_SET_ABSBIT, axis)
    least, most = ([AXES.get(axis, (0, 0))[end] for axis in range(ABS_CNT)] for end in (0, 1))
    # struct uinput_user_dev: name, id, force feedback effects, then absmax, absmin, absfuzz, absflat.
    pad.write(struct.pack("80s4HI", NAME, BUS_USB, VENDOR, PRODUCT, VERSION, 0)
              + struct.pack(f"{4 * ABS_CNT}i", *most, *least, *[0] * (2 * ABS_CNT)))
    fcntl.ioctl(pad, UI_DEV_CREATE)
    down = 0
    while True:
        time.sleep(PRESS_SECONDS)
        down ^= 1
        # struct input_event: the kernel fills in the time.
        pad.write(struct.pack("llHHi", 0, 0, EV_KEY, BTN_A, down) + struct.pack("llHHi", 0, 0, EV_SYN, 0, 0))
