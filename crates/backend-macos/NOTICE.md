# Notices: backend-macos phone_link

The userspace RNDIS design (feth + BPF data path, the RNDIS control state machine, the batching strategy) follows:

- **TetherKitNext**, Copyright (c) 2026 Issen Software Group, MIT License.
  <https://github.com/AA-EION/TetherKitNext>. It is itself a fork of:
- **TetherKit**, Copyright (c) 2026 TetherKit contributors (as stated in TetherKitNext's LICENSE), MIT License.
  <https://github.com/XiaoMiku01/TetherKit>. Origin of the userspace RNDIS driver and the feth/BPF data path.
- **androidtether**, Copyright (c) 2026 aarif, MIT License. <https://github.com/aarif2/androidtether>

Status (spike, 2026-12-06): only protocol constants and field offsets (public RNDIS specification values, cross-checked
against TetherKitNext's `protocol.h`) are used. No source code has been copied. If code is ported later, the full MIT
license texts of TetherKit and TetherKitNext (and of androidtether, where applicable) must be added here.
