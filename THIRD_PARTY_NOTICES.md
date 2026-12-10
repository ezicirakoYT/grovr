# Third-party notices

Grovr's decoders are its own code, except for the parts listed here.

## libopus (Opus encoder)

Copyright 2001-2011 Xiph.Org, Skype Limited, Octasic, Jean-Marc Valin, Timothy B. Terriberry, CSIRO, Gregory Maxwell,
Mark Borgerding, Erik de Castro Lopo. Licensed under the BSD 3-clause licence: see
[LICENSES/libopus-BSD.txt](LICENSES/libopus-BSD.txt).

Grovr links libopus (built from source by the `audiopus_sys` crate, ISC licence) to convert songs dragged into chat
apps to small Ogg Opus files (`src/bin/cpu/share.rs`). Grovr's Ogg writer and resampler are its own code.

## libxaac (xHE-AAC / USAC linear-prediction decoder)

Copyright (C) 2018 The Android Open Source Project.
Originally developed and contributed by Ittiam Systems Pvt. Ltd, Bangalore.
Licensed under the Apache License, Version 2.0: see [LICENSES/Apache-2.0.txt](LICENSES/Apache-2.0.txt).

Grovr's USAC LPD decoder (ACELP, TCX, LPC/AVQ decoding, forward aliasing cancellation, bass postfilter) is a Rust
port of libxaac's float LPD decoder, modified to fit Grovr's decoder (and, where it disagreed with the ISO reference
decoder's behaviour, changed to match that). Ported parts:

- `src/bin/cpu/dec/aac/usac/lpd_tables.rs`: tables generated from `ixheaacd_avq_rom.c` and `ixheaacd_rom.c`
- `src/bin/cpu/dec/aac/usac/lpd.rs`:
  - `leader_pos`, `base_point`, `permutation`, `nearest_2d8`, `voronoi`, `re8` from `ixheaacd_avq_dec.c`
  - `read_qn`, `read_point`, `read_avq`, `read_fac`, `Lpd::read` from `ixheaacd_acelp_bitparse.c`
  - `lsf_abs`, `lsf_rel`, `reorder` from `ixheaacd_lpc_dec.c` and `ixheaacd_lpc.c`
  - `lsp_to_lp`, `interp_lp`, `lpc_gains` and the FDNS loop from `ixheaacd_tcx_fwd_mdct.c`
  - `weight`, `synth_inplace`, `residual`, `preemph`, `deemph`, `weight_gamma` from `ixheaacd_acelp_tools.c` and
    `ixheaacd_tcx_fwd_alcnx.c`
  - `Lpd::decode`, `begin`, `to_fd`, `bpf_after`, `bass_postfilter` from `ixheaacd_lpc.c`
  - `Lpd::acelp`, `pulses` from `ixheaacd_acelp_decode.c`
  - `Lpd::tcx` from `ixheaacd_tcx_fwd_alcnx.c`
  - `Lpd::fd_fac` and the FD→ACELP FAC in `Lpd::decode` from `ixheaacd_imdct.c` and `ixheaacd_fwd_alias_cnx.c`
- `src/bin/cpu/dec/aac/usac/fd.rs`: `Chan::lpd_frame` from `ixheaacd_acelp_bitparse.c`; `Bank::synth_after_lpd`
  from the FAC windowing in `ixheaacd_basic_ops.c` and `ixheaacd_imdct.c`
