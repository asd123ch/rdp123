# IronRDP DVC

RDP123 uses upstream 0.11.0 with one extra size check before decompressing
a compressed first fragment. Oversized messages close only their channel.
RDP123 sets a 128 MiB limit for large graphics frames; smaller channel limits
still apply. Clipboard files stream in chunks on a separate static channel.

RDP Dynamic Virtual Channel (DVC) support.

This crate is part of the [IronRDP] project.

[IronRDP]: https://github.com/Devolutions/IronRDP
