# Direct experimental XBAR and SYS changes

## Driver changes

Each request reads the current control group and offset range. No saved
group is replayed. No background process runs.

- A narrower range rejects requests outside it. Values are never clamped.
- Invalid ranges, incompatible buffers or an invalid current offset block
  group writes, including zero. Unreadable offsets appear as `n/a` in
  `nvoc info` and `null` in JSON.
- If only the write interface is unrecognized, reads can still work.
  Dry runs report known write blockers and exit nonzero.
- `reset --experimental` zeros supported XBAR and SYS frequency and voltage
  offsets, attempts all ordinary resets and rechecks the offsets.
  Any failure returns a nonzero exit status. It also clears
  [curve point offsets](rm-curve.md#with-other-commands).

## Compatibility

The [NVML check](../src/rm/probe/provenance/clock_abi.rs) compares mapped
code with the installed file and checks the linked read/modify/write
sequence. The library, reported driver and loaded module must agree.
The [PCI ID and layout checks](#voltage-requests) apply
only to MSVDD writes. Frequency offsets keep their existing checks.

| RM operation | Command | Bytes |
| --- | --- | --- |
| GET_INFO | `0x20809019` | `0x3030` |
| GET_CONTROL | `0x2080901b` | `0x83c` |
| SET_CONTROL | `0x2080d01c` | `0x83c` |

A compiler change can prevent recognition. A match alone cannot guarantee
driver acceptance. The live RM layout and device checks must also pass.

## Writes and locking

Ordinary and experimental writes share a per-GPU lock under `/run/nvoc`.
nvoc holds it through the entire operation,
including both parts of experimental reset. A busy GPU receives no writes.
Other tools can still race the final read and write.

An apply writes XBAR and SYS after the ordinary settings. With `-c`, each value that
moves to the safe side is written and verified before them, in a write of its own
with the others that do. The safe side is a lower frequency offset or a higher
voltage offset, so the frequency and voltage of a domain can be in different writes.
The old values may only be stable with the old clock lock, and the new ones with the
new lock. The last write then checks the whole request again.

That a positive voltage offset is the safe side is an assumption. The ±5 mV requests
[on the RTX 5090](#hardware-coverage) moved the voltage curves, but stability and
physical voltages were not measured.

Only XBAR and SYS values are checked against their range before the first write. As
in ordinary commands, the driver rejects an invalid `-o`, `-m` or `-c` when it is set.

Mixed commands check the NVML changes before rebuilding the request.
Only selected four-byte frequency and voltage fields change in the fresh group. nvoc
verifies the full readback, graphics and memory offsets, and power limits.
It cannot verify hidden settings or guarantee persistence after exit.

If a write is interrupted or its outcome is uncertain, check `nvoc info`
before retrying. nvoc does not replay settings. It only records the last clock
lock, for `nvoc info --json`.

## Results as JSON

`--experimental --json` prints the same document as [ordinary commands](../README.md#results-as-json).

- XBAR and SYS settings that are written together have the same `status` and
  `error`. The error names the one that is the problem, if any.
- `applied` means that the readback matched, or that no write was needed.
- `failed` means that nothing was written, unless `error` ends with
  `the offsets may have been written`: then the driver or a check after the write
  reported a problem. Check `nvoc info`.
- An apply first checks `-o` and `-m` against [curve point offsets](rm-curve.md#with-other-commands).
  If one is refused, it is `failed` and everything else is `skipped`.
- Then it checks the group. If it cannot be written, it is `failed` and
  every ordinary setting is `skipped`. Otherwise the group is written last, and is
  `skipped` if an ordinary setting failed.
- With `-c`, an apply first writes the lower frequency and higher voltage offsets.
  If that fails, everything else is `skipped`, so the clock lock stays as it was.
  Once written, they stay `applied` whatever happens to the rest, unless nvoc finds
  them changed: then they are `failed` with the ending above.
- With `-c`, an apply also stops before the ordinary settings if another program
  changed the card in the meantime so that one more value would have to go first.
- A reset starts with the group and lists what it clears. A voltage that nvoc
  cannot write on the card is not listed. All four settings are `failed` if nvoc
  got no plan. `curve` follows if [point offsets](rm-curve.md#resets) had to be cleared.
  The ordinary settings are tried even if the group failed, but `gpu_clocks` and
  `mem_offset` can be [`failed` without a write](rm-curve.md#resets) to avoid raised clocks. If the check of the group
  after them fails, it is `failed` with the ending above.
- `results` of a dry run are in the order of the real command.
- A GPU can have `error` next to `results` if no result says what went wrong, for
  example if the driver connection did not close. An error while unloading NVML is
  at the top level.

## Voltage requests

nvoc selects the XBAR and SYS voltage field by [desktop PCI ID](https://download.nvidia.com/XFree86/Linux-x86_64/620.85.02/README/supportedchips.html)
and the available board evidence.
All IDs below use vendor `10de`.

| Desktop GPU | PCI device ID | Rail | Entry offset |
| --- | --- | --- | --- |
| RTX 5060 | `2d05`, `2f06` | 0 | +16 |
| RTX 5060 Ti | `2d04` | 0 | +16 |
| RTX 5070 (GB205) | `2f04` | 0 | +16 |
| RTX 5070 (GB203) | `2c09` | 1 | +20 |
| RTX 5070 Ti | `2c05` | 1 | +20 |
| RTX 5080 | `2c02` | 1 | +20 |
| RTX 5090 | `2b85` | 1 | +20 |

The [RTX 5060 report](https://kovasky.me/blogs/blackwell_xbar_overclocking/#rail-index)
describes XBAR rejecting rail 1 and accepting rail 0.
Using the same rail for SYS is an assumption. Only the RTX 5090 has
independent nvoc curve checks for both domains. Driver acceptance alone
cannot establish the effect on a curve or physical voltage.

For the GB205 RTX 5070, rail 0 is inferred from a [single-rail VBIOS](https://github.com/Panchovix/nvidia-vbios-vix-editor/blob/main/docs/extended-fields.md#single-rail-images-rtx-pro-6000-workstation-rtx-5060-ti-rtx-5070)
and [PCB inspection](https://unikoshardware.com/2025/04/zotac_gaming_rtx-5070-solid-oc.html).
The GB203 RTX 5070 retains rail 1 by analogy with the [RTX 5070 Ti](https://unikoshardware.com/2025/04/rog-strix-rtx-5070-ti-oc-review.html).
Neither 5070 mapping has direct RM verification. Reset only clears the
selected rail. A previous rail 1 request on GB205 will remain untouched.

Voltage writes during apply or experimental reset require the v35 mask `0x1ff` with
domain IDs `0,1,4,2,20,19,21,6,3` in slot order and the usual driver checks.
No alternate rail is tried. Unknown models, including laptops, stay
read-only for voltage. Unmapped rails appear as `n/a` or JSON `null`.

## Hardware coverage

On an RTX 5090 with driver 620.85.02, separate ±5 mV requests shifted
all 127 points of the selected XBAR or SYS voltage curve. Reset restored
the original curves. The combined test verified +100 MHz XBAR, +10 MHz SYS
and both voltage requests alongside graphics, memory and power settings.
Loaded clocks, stability and physical voltages remain unverified.

## Information

`nvoc info --json` includes `xbar_offset_mhz`, `sys_offset_mhz`,
`xbar_msvdd_offset_mv` and `sys_msvdd_offset_mv`. Unavailable values are
`null`. These fields describe configured requests. The driver ranges for the
two frequency offsets are in `xbar_offset_min_mhz`, `xbar_offset_max_mhz`,
`sys_offset_min_mhz` and `sys_offset_max_mhz`. The limits nvoc sets for the
voltages are in `xbar_msvdd_offset_min_mv`, `xbar_msvdd_offset_max_mv`,
`sys_msvdd_offset_min_mv` and `sys_msvdd_offset_max_mv`, and `null` where
[voltage requests](#voltage-requests) are read-only.

`info --experimental` checks the live clock layout before measuring XBAR
and SYS. It accepts compatible driver updates without a version allowlist.
The JSON `advanced` object includes raw kHz and µV values. Its
`write_support` field describes the read-only diagnostic query. Use
`--dry-run` to check the direct writer on your installed driver.
