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

**Status:** M3 — preemptive scheduling with per-task budgets and a working kill
switch. Next up is M3.5: framebuffer and keyboard.

Read [DESIGN.md](DESIGN.md) for the architecture, milestones, and reasoning.

Three agents share one CPU. `runaway` has no exit condition, never yields, and
does nothing cooperative — the agent stuck retrying a malformed input at 2am.
It is stopped anyway, because stopping it was never its decision:

```
[boot] paging             ok  (phys mapped at 0x20000000000)
[boot] heap               ok  (1024 KiB at 0x444444440000)
[boot] pic + timer        ok  (100 Hz)

[sched] 3 agents ready — starting preemption

  [invoice-sum]  40/200 files
  [mail-triage]  pass 1/4
  [runaway]      retry #10 (never stops)
  [invoice-sum]  80/200 files
  ...
[sched] KILLED runaway — budget exhausted after 40 ticks

[sched] 87 ticks elapsed
        kernel         idle
        invoice-sum    Finished   4/400 ticks
        mail-triage    Finished   3/400 ticks
        runaway        Exhausted  40/40 ticks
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
