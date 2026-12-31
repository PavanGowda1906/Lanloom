# Notices: backend-macos phone_link

The userspace RNDIS design (feth + BPF data path, the RNDIS control state machine, the batching strategy) learned from:

- **TetherKitNext**, Copyright (c) 2026 Issen Software Group, MIT License.
  <https://github.com/AA-EION/TetherKitNext>. It is itself a fork of:
- **TetherKit**, Copyright (c) 2026 TetherKit contributors (as stated in TetherKitNext's LICENSE), MIT License.
  <https://github.com/XiaoMiku01/TetherKit>. Origin of the userspace RNDIS driver and the feth/BPF data path.
- **androidtether**, Copyright (c) 2026 aarif, MIT License. <https://github.com/aarif2/androidtether>

What is used: the design, protocol constants, field offsets (public RNDIS values, cross-checked against TetherKitNext's
`protocol.h`) and measured values of macOS interfaces (cross-checked against its `darwin_abi.h`). The code is
written in Rust for Lanloom; the three projects are C, C++ and Swift. A comparison with their full history on 2026-12-31
found no copied files or passages. A few small routines follow androidtether closely: the search for a free `feth` pair,
the 32-bit read and write helpers, and the number of tries for a control response.

All three are under the MIT License, whose text is the same for all of them:

> Permission is hereby granted, free of charge, to any person obtaining a copy
> of this software and associated documentation files (the "Software"), to deal
> in the Software without restriction, including without limitation the rights
> to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
> copies of the Software, and to permit persons to whom the Software is
> furnished to do so, subject to the following conditions:
>
> The above copyright notice and this permission notice shall be included in all
> copies or substantial portions of the Software.
>
> THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
> IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
> FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
> AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
> LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
> OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
> SOFTWARE.
