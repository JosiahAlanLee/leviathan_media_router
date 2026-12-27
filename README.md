# Leviathan Media Router

A bootable Rust instrument that plays a tracker pattern and responds to control messages over Ethernet. It runs as an x86-64 UEFI application. The music is synthesized on the machine that boots it.

[Leviathan](https://github.com/JosiahAlanLee/Leviathan) supplies the tracker, synthesizers and [ByteBus LAN protocol](https://github.com/JosiahAlanLee/Leviathan/blob/main/docs/BYTEBUS_LAN.md). [Arr-net](https://github.com/JosiahAlanLee/arr_net) supplies the network stack, Ethernet framing and firmware support. This repository connects them to an Intel HD Audio output driver.

**Experimental.** The QEMU prototype exchanges control packets and produces stereo sound. Software emulation has repeated audio buffers and missed deadlines. Real hardware remains untested.

See the [implementation and test notes under review](https://github.com/JosiahAlanLee/leviathan_media_router/pulls) for the current prototype.

[BSD 3-Clause](LICENSE)
