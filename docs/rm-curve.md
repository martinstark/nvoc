# Per-point V/F curve offsets

`nvoc curve` reads the GPU voltage/frequency curve and can set the offset of
each point. It uses an undocumented NVIDIA interface.

> **Writes were tested on one idle RTX 5090 with driver 620.85.02, never under load.**
> See [what was tested](#what-was-tested) before you rely on this.

**Apply all other settings before the curve, and never `-m` after it.** Setting the
memory offset, even to its current value, overwrites every point offset.

## What was tested

On that one GPU, idle, reading the curve after each step:

| Step | Result |
| --- | --- |
| `--flatten 900mV` with `-o 856` active | 54 points stored -1000 MHz, the rest kept +856. Reported 2820 MHz from 900 mV up |
| `--set 450-900mV=+856 --flatten 900mV` on an all-zero curve, no `-o` | All 127 points applied in one edit. The same reported curve |
| `-x 90` (from 100), then `-p 105` and `-c 200,2860` (both already set) on a flattened curve | Each left every point offset as it was |
| `-m 3000` on a flattened curve, with a build that did not refuse it | NVML offset 856: every point went back to +856, and the reported top rose from 2820 to 4095 MHz. NVML offset 0: every point went to 0 |
| `-m 3000` on a flattened curve with NVML at 856, with a build that refused every `-m` without `-o 0` on an edited curve | Refused, curve unchanged |
| `curve --reset` with `-o 856` active | Every point stored 0, but NVML still reported 856. `-m` without `-o` was then refused |
| `-o 0` alone, and `-c 200,2860 -o 0 -m 3000`, on an edited curve with NVML at 0 | Every point stored 0. With `-c`, the offset was written before the clock lock |
| `-c 200,2860 -o 500` after `curve --reset`, with NVML still at 856 | The clock lock was written first, then every point stored +500 |
| `--flatten 900mV` with `-o 500` active | Reported 2460 MHz from 900 mV up |
| `reset` on a flattened curve and with plain `-o 856` | Every point stored 0. The offsets were cleared before the clock lock was released |
| `reset --experimental` on a flattened curve | The same, after XBAR, SYS and the curve were cleared |

The two `-m` results fit one explanation: `-m` rewrites every point from the graphics
offset that NVML reports.

Not tested:

- stability, clocks and voltages under load
- suspend and reboot
- `-y`, `-xm` and `-ym` on an edited curve
- `--file`, edits of single points, and offsets other than the ones above
- `-o` and `-m` on an edited curve as [described below](#with-other-commands): the warnings, the
  refusal and the order with three writes. These ran on a simulated GPU only
- the boot service below
- a step that fails, and the clock lock that nvoc then keeps. These ran on a simulated GPU only
- any other GPU, board or driver

## Model

Every point stores one offset. The requested clock is `base + offset`.
The driver reports a separate clock for each point, which `nvoc curve` shows
next to the base.

- `-o` is stored in the same place, once in every point. A point offset
  **replaces** the `-o` value there. With `-o 856` active,
  `--set 950mV=-15` lowers that point by 871 MHz.
- Base clocks are not constants. They moved by a few steps between reads on
  the same GPU. All clocks in these docs are examples, so read your own with
  `nvoc curve`.
- Voltages are the nominal voltages of the points, not measurements.
- Offsets are signed kHz. Reported clocks confirm the unit for a positive value. The
  flatten tests cannot confirm it for a negative one, because the driver raises the tail.
- The offset range is the one the driver reports for the GPC clock domain.
  It does not report a range for points.

## Editing

```bash
nvoc curve --experimental --dry-run --set 950mV=-15       # preview, no root
sudo nvoc curve --experimental --set 950mV=-15            # write
sudo nvoc curve --experimental --set 78-80=-15 --set 1000mV=-7.5
sudo nvoc curve --experimental --file curve.txt           # or - for stdin
sudo nvoc curve --experimental --flatten 900mV
sudo nvoc curve --experimental --reset
```

A selector is a point (`72`), a point range (`60-72`), a voltage (`900mV`) or a
voltage range (`450-900mV`). A single voltage must match a point exactly. A file
has one `SEL=MHZ` per line. Blank lines and `#` comments are allowed.

There is no target clock option. The offset for a target is
`target - base_mhz`, using the values from `nvoc curve --json`.

nvoc refuses an edit when

- an offset is outside the range, or two selectors name the same point
- a changed point would request 0 MHz or less
- the `--flatten` point is the last one, or does not have the highest request

It only warns when an edit puts a point below an earlier one, because the driver
may then raise it, and when the highest requested clock rises.

`--flatten` gives every higher point the minimum offset and relies on the driver
to raise those points to the anchor's clock. That behaviour was first reported by
[Green Curve](https://github.com/aufkrawall/green-curve), and the flattens tested here
confirmed it for the reported clocks. nvoc reads them after the write and says if the result is
not flat. `nvoc curve` ends with a line such as `flat at 2820MHz from 900mV` while the
edited top is flat. The line is left out if the base clocks from that point up are within
15 MHz of each other, because they then report close clocks without a flatten.

### First edit

Start with one point and a small lowering value. Save your work, disable any boot
service that applies settings, and pick a `-c` limit well below your usual clock.

This assumes an **all-zero table**, so run `sudo nvoc reset` first and check that
`nvoc curve` shows `+0MHz` everywhere. With `-o 856` active, the same edit lowers
the point by 871 MHz instead of 15, and the undo does not bring `-o` back.

```bash
sudo nvoc -c 200,2000
nvoc curve --experimental --dry-run --set 950mV=-15
sudo nvoc curve --experimental --set 950mV=-15
nvoc curve                                          # only 950 mV should store -15
sudo nvoc curve --experimental --set 950mV=0
nvoc curve                                          # all zero again
```

Stop if a result is not `applied`, or if another point changed.

## Replacing `-o` with a curve

Keep `-o` at 0 and put the offset into the curve, in the same single edit as the flatten:

```bash
sudo nvoc -c 200,2860 -o 0 -m 3000 -p 105
nvoc curve --experimental --dry-run --set 450-900mV=+856 --flatten 900mV
sudo nvoc curve --experimental --set 450-900mV=+856 --flatten 900mV
nvoc curve                                          # flat at 2820MHz from 900mV
```

**These numbers are examples from one RTX 5090.** Use your own, and start the range at
the lowest voltage that `nvoc curve` shows.

**Why `-o 0`:** an older nvoc or another tool may set the memory offset later, which
rewrites every point from the NVML graphics offset. With `-o 0` the curve then falls back
to stock clocks. With `-o 856` and only a flatten on top, it goes back to the full +856
curve without the flat top, which reported up to 4095 MHz on this card.

**Set `-c` first and keep it.** It caps the clock if the edit does not become what you
asked for, or if something rewrites the curve later. The stock curve also reaches higher
clocks than the flat top, so the cap matters there too.

The first command is also accepted on an edited curve. `-o 0 -m` should clear the points,
and nvoc warns if any offset is left. The GPU then runs on the stock curve until the edit is back.

Other shapes, for a GPU that ran `-c 200,2860 -o 856`. There 900 mV has a base of 1965 MHz
and 910 mV a base of 2047 MHz, so the 2860 MHz limit sits at about 910 mV:

| Edit | Effect |
| --- | --- |
| `--set 450-900mV=+856 --flatten 900mV` | The one above. Top at about 2820 MHz, roughly one voltage point lower |
| `--set 450-900mV=+856 --set 910mV=+813 --flatten 910mV` | Top at 2860 MHz. This is a cap at the current operating point, **not an undervolt** |
| `--set 450-895mV=+856 --set 900mV=+895 --flatten 900mV` | Requests 2860 MHz at a lower voltage. 900 mV is raised, so its stability is untested |

- Only the first of these was written to a GPU.
- To change `-m` later, repeat both commands with the new value. With `-o 0`, `-m` alone
  replaces the curve with the stock one.
- With `-o 856` already active, `--flatten 900mV` alone gives the same curve, but without
  the safer fallback.
- Wide edits may end as `partial` on boards that hold low points at 0.
- To go back, run `sudo nvoc curve --experimental --reset`, then your old command. If that
  has `-m`, it needs `-o` too, because NVML can still report an earlier graphics offset.

## With other commands

"Point edits" means the stored offsets are not what `-o` alone would store: they
differ from each other, or they are more than 15 MHz from the reported graphics
offset. Points that store 0 and have a base under 500 MHz are not counted, because some
boards may hold low points at 0. nvoc cannot tell those from low points that you set to 0,
so `-m` and a nonzero `-o` warn before they go ahead, also in a dry run:

```text
warning[curve]: points up to 790mV store 0 and may be overwritten
```

With `--json`, warnings are in `gpus[].warnings` instead.

There is no such warning with `-o 0`, and `reset --experimental` needs no curve step for it.
A uniform edit within 15 MHz of the graphics offset is not recognized as an edit.

| Command | With point edits in place |
| --- | --- |
| `-o N`, with or without `-m` | Applied, with a warning that the edits were replaced. Every point then stores N |
| `-o 0` | The same, and leftover offsets are a second warning. This can remove a flatten and so raise the top of the curve, but not above stock |
| `-m N` without `-o`, also `-m 0` or the current value | Copies the NVML graphics offset to every point. [Refused](#refused--m) if that raises a point above stock, or if the offset cannot be read. Otherwise applied with the same warning |
| `-m N` with every point at 0 | Refused in the same way if NVML still reports a graphics offset of more than 15 MHz. If that offset cannot be read, it warns and continues, also if every point stores the same other offset |
| `-c`, `-p`, `-x` | Applied without looking at the curve. They left it unchanged when [tested](#what-was-tested) |
| `-y`, `-xm`, `-ym` | Applied without looking at the curve. Whether they disturb it was not tested |
| `reset` | See [resets](#resets). It has no curve step, but `-o 0` should clear the points |
| `reset --experimental` | The same, with one write that clears the points before it |

If the curve cannot be read, `-o` and `-m` print a warning and continue as if there were
no point edits.

After `-o` or `-m`, also if a step failed, nvoc reads the curve and warns if a stored offset
changed:

```text
warning[curve]: -o replaced your curve edits, apply the curve again
```

It names `-m` only if there was no `-o`. If the curve cannot be read, the edits "may have" been
replaced. A dry run says "would replace".

### Refused `-m`

`-m` without `-o` is refused before anything is written if NVML reports a graphics offset above
0 and a point stores less than that. This has no tolerance once the curve counts as edited:

```text
error[mem offset]: nothing applied: -m would also set every curve point to +856MHz, which raises clocks.
  Choose the core offset in the same command:
    sudo nvoc -o 0 -m 3000      stock core clocks
    sudo nvoc -o 856 -m 3000    +856MHz on every point, raises clocks
  Then apply your curve edits again.
```

If the command had other options, the choices are `add -o 0` and `add -o 856`. `-o` applies to
every GPU that `-d` selects. With `--json`, the same text is on one line in the `failed`
`mem_offset` result, and all other settings are `skipped`.

### Order of `-c` and `-o`

With `-c` and `-o` in one command, a lower core offset goes before the clocks, and any other
one after them. "Lower" is compared with the highest offset that a point stores. If the curve
cannot be read, it is compared with what NVML reports, and the order can then be wrong if the
two differ, for example after `curve --reset`.

On an edited curve, a positive `-o` can be lower than some points and higher than others. No
single write is then safe with both the old and the new clock lock, so nvoc sets the core offset
to 0, then the clocks, then the new offset.

- The results have one `gpu_offset`, in the place of the last write.
- If the first write fails, `gpu_offset` is `failed` and the rest is `skipped`.
- If the clocks or the last write fail, the result's `error` ends with
  `after the core offset was set to 0`. If the clocks failed, `gpu_offset` is `skipped`
  although the core offset is 0.
- A dry run shows it as a warning.

Without `-c`, nvoc writes the new offset directly, under the clock lock that is there.

### Resets

Both use the same order for every curve:

1. `reset --experimental` only: XBAR and SYS, then the points if there are point edits
2. graphics offset 0, memory offset 0
3. GPU clocks unlocked, unless a point still stores a positive offset, however small
4. memory clocks, power limit
5. a last read of the curve. Leftover offsets are an error

- If the lock is kept, `gpu clocks` fails with the reason. The other steps are still tried.
- If the graphics offset can never be cleared, run `sudo nvoc curve --experimental --reset`,
  then `sudo nvoc reset`, both with this version of nvoc or newer, because older ones have no
  `curve`. Neither reset has a curve step for what `-o` stored.
- If the graphics offset could not be cleared, setting the memory offset could put it back in
  points that are lower now. Then `mem offset` is not reset and fails with that reason.
- If the curve cannot be read, step 3 uses the graphics offset that NVML reports. It counts
  as 0 if NVML does not support one.
- If that cannot be read either, plain `reset` unlocks, but not if step 2 failed for the
  graphics offset. `sudo nvidia-smi -rgc` is then the last resort. It releases the lock with
  the offset possibly still raised.
- `reset --experimental` is stricter about an unreadable curve. It keeps the lock if NVML's
  offset cannot be read either, or if step 2 failed for the graphics offset. Plain `reset`
  follows the rules above and can release it. If the driver has no curve interface, both do
  the same.
- If the curve cannot be read at the end, plain `reset` warns. `reset --experimental` reports
  `curve state unknown` and exits 1.
- XBAR and SYS never keep the lock. `reset --experimental` releases it even if their reset
  failed, and plain `reset` does not touch them, so raised offsets stay without a lock.

All of these commands stay silent if the driver has no such interface for the GPU.

### Boot services

A service that sets `-o` also succeeds on an edited curve and replaces it. The warning is
only in its log. One that sets `-m` without `-o` can be [refused](#refused--m). To keep the
curve, apply it again after the settings:

```ini
ExecStart=/usr/bin/nvoc -c 200,2860 -o 0 -m 3000 -p 105
ExecStart=/usr/bin/nvoc curve --experimental --set 450-900mV=+856 --flatten 900mV
```

This was not tested as a service. The values are examples from one card, so test your own
edit by hand first. Whether edits survive suspend is unknown. They are expected, not
verified, to be gone after a reboot.

## How a write works

| RM operation | Command | Bytes |
| --- | --- | --- |
| INFO | `0x2080902a` | `0x324` |
| STATUS | `0x2080902b` | `0x1810` |
| GET_CONTROL | `0x2080902c` | `0x1014` |
| SET_CONTROL | `0x2080d02d` | `0x1014` |

All start with a u32 header and a 32-byte point mask.
INFO has 3 bytes per point from `+0x24`, which name its type. CONTROL has 16 bytes
per point from `+0x24`: the type, a zero mode word and the offset in kHz at `+8`.
STATUS has 24 bytes per point from `+0x28`: the reported clock at `+4`, voltage at
`+8` and base clock at `+16`. nvoc checks these fields on every read and refuses
any other shape. Only graphics points are ever written, never memory points.

nvoc takes the same per-GPU lock as every other write, checks the installed library,
and reads the table again. If that still matches the plan, it sends **one** SET with
only the changed points. It never retries, splits, rolls back or replays a write.
Then it reads everything back. Nothing else in the table may differ, and neither may
the clock-domain settings, memory offset or power limits.

`curve --reset` needs only INFO and CONTROL. If the clocks, clock-domain settings, NVML
offsets or power limits cannot be read, it warns and continues without checking them.
Other edits are refused then.

### What the library check shows

NVML does not contain this command, so nvoc reads `libnvidia-api.so.1` as data,
without loading it. The file must belong to root, match the loaded driver version,
and contain NVIDIA's own code for this command with the expected size, mask, entry
start, point count and offset field.

This shows that NVIDIA's library uses this layout. It does not show that your driver
accepts the request or what a value does. The check also does not cover the link
from the point type to the code that stores the offset. nvoc treats type 7 as
graphics points, based on the RTX 5090 and on Green Curve's report for an RTX 5070.
A driver update can stop writes while reads keep working.

## Results

| Status | Meaning | Exit |
| --- | --- | --- |
| `preview` | Dry run, nothing sent | 0 |
| `unchanged` | Already in place, nothing sent | 0 |
| `applied` | Accepted, and the offsets read back as requested. This says nothing about clocks under load | 0 |
| `failed` | The table did not change. `error` says why | 1 |
| `partial` | Some requested points store another offset, nothing else changed | 1 |
| `not_flat` | The offsets read back, but the reported clocks are not flat or are above the request | 1 |
| `uncertain` | A SET was sent, and the final state is not known | 1 |

After `partial`, `not_flat` or `uncertain`, check `nvoc curve` and run
`sudo nvoc reset --experimental`. If the driver does not respond, reboot, and first
disable any boot service that applies settings.

Recovery needs a build that has `nvoc curve`. The reset of an older nvoc has no
step that clears or checks point edits, and nvoc 0.4.0 and older release the clock lock first. Keep the newer
build until `nvoc curve` shows no point edits.

After a write, nvoc reads the reported clocks up to five times within about a second.
They count as flat if they are within 15 MHz of each other.

## JSON

`nvoc curve --json`:

```json
{"driver":"620.85.02","gpus":[{"index":0,"name":"...","uuid":"...","gpu_offset_mhz":856,
 "curve":{"domain":"gpc","offset_min_mhz":-1000,"offset_max_mhz":1000,
 "points":[{"index":72,"voltage_mv":900,"mhz":2820,"base_mhz":1965,"offset_mhz":856}]}}]}
```

Edits, with or without `--dry-run`:

```json
{"dry_run":false,"ok":true,"gpus":[{"index":0,"uuid":"...","results":[{"setting":"curve",
 "status":"applied","plateau_mhz":2820,"points":[{"index":73,"voltage_mv":910,
 "from_offset_mhz":856,"to_offset_mhz":-1000,"requested_mhz":1047,"read_offset_mhz":-1000}],
 "warnings":[]}]}]}
```

- `points` lists only changed points. `read_offset_mhz` is `null` without a readback.
  `voltage_mv` and `requested_mhz` are `null` if a reset could not read the clocks.
- `plateau_mhz` is the highest clock the driver reports from the flatten point up. It is
  present only if that part is flat.
- `warnings` of an edit belong to its result. Those of apply and reset are in
  `gpus[].warnings`, and absent if there are none.
- An error can be in three places: at the top level (missing root, a bad file, no such
  GPU), in `gpus[].error` (the GPU could not be read), or in `gpus[].results[].error`
  (the edit was refused or the write went wrong). The first two come with an `error_kind`,
  as in [other commands](../README.md#results-as-json).
- `nvoc capabilities` lists `curve.read` and `curve.edit`. That is about the build, not
  about your GPU or driver.
- Usage errors exit with 2 and print no JSON.
