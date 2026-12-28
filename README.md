# NVOC - NVIDIA GPU Overclocking

GPU overclocking and undervolting utility for NVIDIA Blackwell GPUs on Linux (Help wanted with Ada Lovelace and Ampere GPU support, see [Issues](https://github.com/martinstark/nvoc/issues)).

Supports single and multi GPU setups. Filter GPUs by string matching, regex, or uuid.

Born out of my frustration with the lack of an API that is both easy to use in the terminal, and easy to script around.

## Requirements

- Linux
- Blackwell GPU (GeForce RTX 50-series or RTX PRO Blackwell)
- nvidia-open 555+ driver
- nvidia-utils package
- root access

## Install

### AUR (Arch Linux)

```bash
paru -S nvoc-cli
```

### From source

```bash
# Install dependencies (Arch Linux)
sudo pacman -S nvidia-open nvidia-utils

# Build and install
cargo build --release
sudo cp target/release/nvoc /usr/local/bin/
```

## Usage

```bash
# Show GPU information
nvoc info

# List GPUs
nvoc list

# OC
sudo nvoc -c MIN,MAX -o OFFSET -m MEM_OFFSET -p POWER_LIMIT

# Reset
sudo nvoc reset

# Dry Run
nvoc -c 200,2800 --dry-run

# Show the voltage/frequency curve
nvoc curve
```

On Linux x86_64, only one nvoc command can change settings on a GPU at a
time. A busy GPU is skipped with an error. Other GPUs continue normally.
Info and dry runs take no lock. Other tuning tools can still interfere.

### Options

```py
-c, --clocks <MIN,MAX>       # gpu locked clocks (MHz)
-o, --offset <OFFSET>        # graphics clock offset (MHz)
-m, --memory-offset <OFFSET> # memory clock offset (MHz)
-p, --power <PERCENT>        # power limit percentage of default
# use device flag on multi gpu systems, defaults to device 0
-d, --device <SELECTOR>      # gpu device selector:
                             # index | uuid | name:pattern | regex:pattern | all
--json                       # emit json output
--uuid                       # emit device uuids separated by line break (list)
--dry-run                    # preview changes

--experimental               # unlocks experimental direct rm write options
-x, --xbar-offset            # xbar offset (MHz)
-y, --sys-offset             # sys offset (MHz)
-xm, --xbar-msvdd-offset     # xbar msvdd offset (mV)
-ym, --sys-msvdd-offset      # sys msvdd offset (mV)

```

### Examples

```bash
# SINGLE GPU

# 5090 uv example
sudo nvoc -c 200,2820 -o 856 -m 2000 -p 105

# Graphics offset
sudo nvoc -o 200

# Memory offset
sudo nvoc -m 1500

# Power limit
sudo nvoc -p 105

# Locked clocks
sudo nvoc -c 200,2800

# Experimental
sudo nvoc --experimental -x 100 -y 10 -xm 5 -ym -5 --dry-run
sudo nvoc reset --experimental
```

```bash
# MULTI GPU

# Apply to all GPUs
sudo nvoc -d all -o 200

# Using Device ID (unstable across reboots)
sudo nvoc -d 0,1 -c 200,2820 -o 856 -m 2000 -p 105

# Using UUID (stable across reboots)
sudo nvoc -d GPU-1234... -o 856

# Using name pattern (case-insensitive substring match on device name)
sudo nvoc -d name:5090 -o 856
sudo nvoc -d "n:5060 ti" -o 100

# Using a regex pattern (case-sensitive regex search on device name)
sudo nvoc -d "regex:RTX 50[89]0" -o 856
# Optional ' Ti' suffix - matches both "RTX 5060" and "RTX 5060 Ti"
sudo nvoc -d "r:5060( Ti)?" -o 100
```

A high core offset may only be stable with its clock lock. nvoc applies clocks,
core offset, memory offset and power limit in that order, but if `-c` comes with
an `-o` lower than the card's current offset, the core offset goes first. The current
offset is the highest one in the [curve](docs/rm-curve.md), or the one NVML reports if
the curve cannot be read. On an edited curve, `-c` with `-o` can need
[three writes](docs/rm-curve.md#order-of--c-and--o). After a failure the rest is skipped.

A reset clears the core and memory offsets before it unlocks the GPU clocks. If it can
still read a raised core offset, it leaves the GPU clocks locked and reports that as a
failure. It tries the other settings even if one fails, except that the memory offset stays
if setting it could bring back a core offset that was not cleared.

With `--experimental`, an apply writes XBAR and SYS last. But with `-c`, each of
their values that moves to the safe side, a lower frequency offset or a higher
voltage offset, is written and verified before everything else. A reset clears
them first. `--dry-run` shows the order.

Power limits are percentages of the GPU's default power limit. `nvoc` does not enforce a fixed percentage range; the card's NVML min/max power limits decide the effective watts.

### Results as JSON

```bash
sudo nvoc -o 200 -m 9000 -p 105 --json
sudo nvoc reset --json
```

```json
{"dry_run":false,"ok":false,"gpus":[{"index":0,"uuid":"GPU-1234...","results":[
  {"setting":"gpu_offset","status":"applied","requested_mhz":200},
  {"setting":"mem_offset","status":"failed","requested_mhz":9000,"error":"invalid argument"},
  {"setting":"power_limit","status":"skipped","requested_percent":105}
]}]}
```

- `results` are in the order nvoc worked through the settings, which is not fixed.
- `setting` is `gpu_clocks`, `gpu_offset`, `mem_offset`, `power_limit` or, for
  reset only, `mem_clocks`. A power reset has `requested_percent` 100. With
  `--experimental` there are also `xbar_offset` and `sys_offset` with
  `requested_mhz`, and `xbar_msvdd` and `sys_msvdd` with `requested_mv`.
- `curve` is the step of `reset --experimental` that clears the curve points. It is
  only there if it ran.
- `status` is `applied`, `failed`, `skipped` (after a failure) or `preview`
  (`--dry-run`). `skipped` means not set to the requested value. If the failed `error`
  ends with `after the core offset was set to 0`, a skipped `gpu_offset` was set to 0 before.
- `actual_w` is the power limit nvoc sent or would send, in watts after
  clamping to the card's limits. It is not read back from the card. Only
  `applied` and `preview` have it, and `reset --dry-run` does not.
- An error that stops a whole GPU is in its entry, and one before any GPU is
  reached is at the top level. Both have `error` and `error_kind`:
  `permission`, `driver`, `device`, `unsupported`, `busy`, `lock` or `other`.
  A reset also puts leftover [curve offsets](docs/rm-curve.md) there.
- A GPU can have `warnings`, an array of texts about its curve. They are not repeated
  on stderr. Without a warning the field is absent.
- The output is one document (one line, wrapped here). Nothing is printed until
  the end, so if there is no document, the result is unknown.
- Errors in the document are not repeated on stderr. Exit codes are the same as
  without `--json`.
- Usage errors exit 2 with text on stderr and no document.

[Results of XBAR and SYS settings](docs/rm-xbar-direct.md#results-as-json)

### Info

```
$ nvoc info
driver: 620.85.02
gpu 0: NVIDIA GeForce RTX 5090
gpu clock: 1080MHz
gpu offset: 856MHz
mem clock: 810MHz
mem offset: 2000MHz
xbar offset: 100MHz
sys offset: 0MHz
xbar msvdd offset: 0mV
sys msvdd offset: 0mV
temp: 52°C
power: 28W
power limit: 600W (104%)
power range: 400W-575W (600W hard limit)
```

```bash
# JSON
nvoc info --json
```

The JSON also has the offset ranges NVML reports for `-o` and `-m`, as
`gpu_offset_min_mhz`, `gpu_offset_max_mhz`, `mem_offset_min_mhz` and
`mem_offset_max_mhz`. They are `null` if NVML reports no range.

`xbar_offset_min_mhz`, `xbar_offset_max_mhz`, `sys_offset_min_mhz` and
`sys_offset_max_mhz` are the limits nvoc enforces for `-x` and `-y`. They come
from the driver, like the current offsets, and are `null` when those cannot be
read.

`xbar_msvdd_offset_min_mv`, `xbar_msvdd_offset_max_mv`, `sys_msvdd_offset_min_mv`
and `sys_msvdd_offset_max_mv` are the limits for `-xm` and `-ym`. They are nvoc's
own, and `null` if nvoc does not write that voltage on this card or cannot read it.

A range does not mean that nvoc can write on this driver, `--dry-run` checks that.

`gpu_clock_lock` is the clock lock (`-c` or `reset`) that nvoc last applied:

```json
"gpu_clock_lock":{"source":"last_applied","state":"locked","min_mhz":200,"max_mhz":2860}
```

- `state` is `locked`, or `unlocked` with `null` for both clocks.
- It is a record, not a reading, because NVML cannot read locked clocks back. It
  is out of date if another tool, or nvoc 0.4.0 or older, changed the clocks, or
  if the driver was reloaded.
- It is `null` if nvoc has not set the clocks since boot, and on builds other
  than Linux x86_64. It is also `null` if the last `-c` or reset of the clocks
  failed, unless nvoc warned about the record: then the old one may remain.
- The records are in `/run/nvoc-public`. If one cannot be written, nvoc prints a
  warning on stderr, also with `--json`. The result and exit code stay the same.

### Experimental XBAR and SYS offsets

> **Warning:** XBAR and SYS use an undocumented NVIDIA interface. A driver
> update can change what a field means without changing its size or location.
> Checks may still pass and nvoc could change the wrong setting.

[direct rm docs](docs/rm-xbar-direct.md)

### Voltage/frequency curve

```bash
# Every point: voltage, reported clock, base clock and stored offset
nvoc curve
nvoc curve --json

# Preview, no root needed
nvoc curve --experimental --dry-run --set 950mV=-15

# Set points by voltage, point number or range
sudo nvoc curve --experimental --set 950mV=-15 --set 78-79=-7.5
sudo nvoc curve --experimental --file curve.txt

# Several ranges in one write, then flat from 900 mV. Ranges include both ends and cannot overlap.
# Example values from one RTX 5090, use your own
sudo nvoc curve --experimental \
  --set 450-800mV=0 \
  --set 810-850mV=+600 \
  --set 860-900mV=+856 \
  --flatten 900mV

# Lower everything above one point, so the curve is flat from there
sudo nvoc curve --experimental --flatten 900mV

# Set every point to 0, including what -o stored
sudo nvoc curve --experimental --reset
```

> **Warning:** Curve edits use an undocumented NVIDIA interface. On one idle RTX 5090 with
> driver 620.85.02, the curve edit in the recipe below, `curve --reset` and both resets worked
> as described. What nvoc does after a failed step ran on a simulated GPU only.
> **Load, suspend, reboot and other GPUs were not tested**, see
> [what was tested](docs/rm-curve.md#what-was-tested).
> Use `--dry-run` first, and disable any boot service that applies settings.

**Apply `-c`, `-o`, `-m` and `-p` before the curve, and never `-m` after it.** Setting
`-m`, even to its current value, overwrites every point offset.

A point offset replaces the `-o` value at that point, it is not added to it.
nvoc does not store curve edits, so keep the command or a `--file`.
`-o` and `-m` replace all point offsets, and nvoc warns that you have to apply the curve again.
There is one exception: `-m` without `-o` is refused if it would raise a point above stock,
because it copies the graphics offset in `nvoc info` to every point. It is also refused if
the curve is edited and that offset cannot be read. The error shows what to run instead.
This was tested on a simulated GPU only, not on hardware.
With `-o 856` active, `--set 950mV=-15` lowers that point by 871 MHz.

For a first edit, start from an all-zero curve with a conservative `-c`:

```bash
sudo nvoc reset
nvoc curve                                          # every offset should be +0MHz
sudo nvoc -c 200,2000
nvoc curve --experimental --dry-run --set 950mV=-15
sudo nvoc curve --experimental --set 950mV=-15
nvoc curve
sudo nvoc curve --experimental --set 950mV=0
nvoc curve
```

To recover, run `sudo nvoc reset --experimental` with a build that has `nvoc curve`.
The reset of an older nvoc has no step that clears or checks point offsets.

#### Offset and flat top in one edit

```bash
# Example values from one RTX 5090, use your own
sudo nvoc -c 200,2860 -o 0 -m 3000 -p 105
nvoc curve --experimental --dry-run --set 450-900mV=+856 --flatten 900mV
sudo nvoc curve --experimental --set 450-900mV=+856 --flatten 900mV
```

This puts the offset into the curve up to 900 mV and lowers the points above it. The aim is
that the GPU never asks for more than that voltage. The top clock is then the base clock at
900 mV plus 856 MHz, about 2820 MHz on that card. Base clocks differ between GPUs and change
slightly over time, so check yours with `nvoc curve`.

- **Keep `-o` at 0.** If an older nvoc or another tool sets the memory offset later, the
  curve falls back to stock clocks. With `-o 856` it would go back to the full overclock
  without the flat top.
- **Set `-c` first and keep it.** It still caps the clock if the curve is rewritten or the
  edit does not become what you asked for.

See [curve docs](docs/rm-curve.md) for more recipes, results, recovery and JSON fields.

### Experimental information

```bash
nvoc info --experimental
nvoc info -d all --experimental --json
```

Shows offset ranges, configured requests and measured XBAR/SYS clocks on
compatible driver layouts. Queries are read-only. If the layout is
unrecognized, ordinary NVML info remains available.

See [driver support and JSON fields](docs/rm-xbar-direct.md#information).

### List

```
$ nvoc list
0 - NVIDIA GeForce RTX 5090 - GPU-1234...
```

```bash
# UUIDs only, separated by line break, no labels
nvoc list --uuid

# JSON
nvoc list --json
```

### Capabilities

```
$ nvoc capabilities
version: 0.5.0
features: apply.json, curve.edit, curve.read, experimental.json, experimental.offsets, info.experimental_ranges, info.gpu_clock_lock, info.msvdd_ranges, info.offset_ranges, reset.json
```

```bash
# JSON
nvoc capabilities --json
```

Lists what this build of nvoc supports, for programs that run it. Works
without root, a driver or a GPU. A listed feature may still be unsupported by
the GPU.

### Monitor

```bash
watch -n 1 nvoc info
```

### Apply on Boot (systemd)

To apply settings on every boot, install a oneshot service:

```ini
# /etc/systemd/system/gpu-oc.service
[Unit]
Description=GPU overclock settings
After=multi-user.target

[Service]
Type=oneshot
ExecStart=/usr/bin/nvoc -c 200,2820 -o 856 -m 2000 -p 105

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now gpu-oc.service
```

Replace the `ExecStart` arguments with your tuned values. Adjust the binary path to `/usr/local/bin/nvoc` if you installed from source.

A service that sets `-o` replaces curve edits when it runs again. One that sets `-m` without
`-o` can be refused then. See [boot services](docs/rm-curve.md#boot-services).

On multi-GPU systems, pin by UUID (`-d GPU-...`) or by model (`-d name:5090`, or `-d "r:50[89]0"` for a regex match). NVML device indices aren't guaranteed stable across reboots.

## Limitations

NVML only supports one graphics offset for the whole curve. Per-point offsets go
through a non-public driver interface instead, see [curve docs](docs/rm-curve.md).
That needs Linux x86_64 and a driver library that nvoc recognizes. Writing point
offsets is experimental and was tested on one GPU only, not under load.

nvoc sets offsets, not voltages. The voltages shown are those of the curve points,
not measurements.
