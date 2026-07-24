# Slider

An agent-native operating system.

Traditional OSes schedule *processes*. Slider schedules *agents* — with
capabilities, budgets, and a kill switch that lives in the scheduler instead
of on top of it.

```
SLIDER                                    today: ₹340 left

  RUNNING
  ▸ mail-triage      sorting inbox           2m14s   1.2k tok  [mail.read]
  ▸ csv-report       140/200 files           0m31s   0.4k tok  [fs.read:/data]

  SLEEPING
  ▹ backup-watch     wakes 02:00             slept 6h ago

  >_ _
```

**Status:** M1 — boots in QEMU with serial logging, GDT/TSS, IDT and a panic
handler. Next up is M2: paging and a heap.

Read [DESIGN.md](DESIGN.md) for the architecture, milestones, and reasoning.

```
   ▄▄▄  SLIDER
         an agent-native operating system
         v0.1.0  ·  M1

[boot] gdt + tss          ok
[boot] idt                ok
[boot] trap roundtrip     ok
[boot] memory             248 MiB usable in 3 regions
[boot] framebuffer        1280x720  Bgr  24 bpp

[boot] M1 complete — idle
```

## Why

An agent running on Linux today has your entire account's permissions. It can
read `~/.ssh`, it can `rm -rf`, it can burn your API credits overnight — and
the kernel has no idea an agent is running at all. It just sees `python3`.

Slider makes the agent a kernel primitive:

- **No ambient authority** — an agent touches only what it holds a capability
  for. Everything else doesn't exist for it.
- **A real kill switch** — killing an agent means the scheduler stops running
  it. It cannot block or ignore that.
- **Tokens as a kernel resource** — metered like CPU and RAM.
- **Agents outlive reboots** — freeze mid-execution, resume tomorrow.

## What it is not

Not a desktop. No browser, no games, no media, no daily-driver ambitions.
It's a control room for agents, not a place you work yourself.

## Build

Prerequisites:

```
winget install --id Rustlang.Rustup -e
winget install --id SoftwareFreedomConservancy.QEMU -e
```

`rust-toolchain.toml` pins nightly and pulls the `x86_64-unknown-none` target
plus the `rust-src` and `llvm-tools` components automatically. Nightly is
required because `extern "x86-interrupt"` is still unstable, and interrupt
handlers cannot be written without it.

```
cargo run -p boot           # build kernel + BIOS/UEFI disk images
cargo run -p boot -- run    # ... and boot it in QEMU
```

## License

TBD
