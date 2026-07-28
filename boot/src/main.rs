//! Build runner.
//!
//!   cargo run -p boot          build kernel + images
//!   cargo run -p boot -- run   ... and boot it in QEMU
//!
//! Two images are produced from one kernel binary: BIOS for QEMU and the
//! future web build, UEFI for real hardware. Building both from day one keeps
//! the real-hardware path free instead of expensive later.

mod iso;

use std::path::{Path, PathBuf};
use std::process::{exit, Command};

const KERNEL_TARGET: &str = "x86_64-unknown-none";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let run = args.iter().any(|a| a == "run");
    // No QEMU window: serial goes to this terminal and nothing else appears.
    // Useful when the framebuffer is not what you are looking at.
    let headless = args.iter().any(|a| a == "--headless");

    let workspace = workspace_root();
    let kernel = build_kernel(&workspace);
    let agent = build_user(&workspace);

    let out = workspace.join("target");
    let bios = out.join("slider-bios.img");
    let uefi = out.join("slider-uefi.img");

    println!("[boot] writing images");
    // The agent rides along as a ramdisk rather than being linked into the
    // kernel. It is data the kernel parses at boot, and keeping it at arm's
    // length keeps that honest — the loader cannot quietly rely on knowing
    // what it is loading.
    bootloader::BiosBoot::new(&kernel)
        .set_ramdisk(&agent)
        .create_disk_image(&bios)
        .expect("failed to create BIOS image");
    bootloader::UefiBoot::new(&kernel)
        .set_ramdisk(&agent)
        .create_disk_image(&uefi)
        .expect("failed to create UEFI image");

    println!("       bios  {}", bios.display());
    println!("       uefi  {}", uefi.display());

    // The distributable artifact. The .img files boot from USB; this is what
    // VMs want attached as a CD, and what a person expects to download.
    let iso_path = out.join("slider.iso");
    match iso::build(&iso_path, &bios, &uefi) {
        Ok(()) => {
            let size = std::fs::metadata(&iso_path).map(|m| m.len()).unwrap_or(0);
            println!("       iso   {}  ({} MiB)", iso_path.display(), size / (1024 * 1024));
        }
        Err(e) => eprintln!("[boot] iso build failed: {e}"),
    }

    if run {
        run_qemu(&bios, headless);
    } else {
        println!("[boot] pass `-- run` to boot it in QEMU");
        println!("       add --headless for serial only, no window");
    }
}

fn build_kernel(workspace: &Path) -> PathBuf {
    println!("[boot] building kernel ({KERNEL_TARGET})");

    let status = Command::new(env!("CARGO"))
        .current_dir(workspace)
        .args(["build", "-p", "kernel", "--target", KERNEL_TARGET])
        .status()
        .expect("failed to invoke cargo");

    if !status.success() {
        eprintln!("[boot] kernel build failed");
        exit(1);
    }

    // Debug for now; M10-era release builds will need this to follow --release.
    let path = workspace
        .join("target")
        .join(KERNEL_TARGET)
        .join("debug")
        .join("kernel");

    if !path.exists() {
        eprintln!("[boot] kernel binary missing at {}", path.display());
        exit(1);
    }

    path
}

/// Locate QEMU.
///
/// The Windows installer does not add itself to PATH, so relying on PATH alone
/// means `cargo run` fails on a machine where QEMU is installed and working.
fn find_qemu() -> Option<String> {
    const EXE: &str = if cfg!(windows) {
        "qemu-system-x86_64.exe"
    } else {
        "qemu-system-x86_64"
    };

    // PATH first: an explicitly installed one should win over a stray copy.
    if Command::new(EXE).arg("--version").output().is_ok() {
        return Some(EXE.to_string());
    }

    let candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\Program Files\qemu",
            r"C:\Program Files (x86)\qemu",
            r"C:\qemu",
        ]
    } else {
        &["/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"]
    };

    candidates
        .iter()
        .map(|dir| Path::new(dir).join(EXE))
        .find(|path| path.exists())
        .map(|path| path.display().to_string())
}

/// Build the ring 3 agent.
///
/// Its own workspace with its own target dir: it links at a fixed address with
/// flags that would be wrong for anything else, and a nested cargo invocation
/// sharing a target directory contends on the same lock.
fn build_user(workspace: &Path) -> PathBuf {
    println!("[boot] building agent  ({KERNEL_TARGET}, release)");

    let dir = workspace.join("user");
    let status = Command::new(env!("CARGO"))
        .current_dir(&dir)
        .args(["build", "--release"])
        .status()
        .expect("failed to invoke cargo for the agent");

    if !status.success() {
        eprintln!("[boot] agent build failed");
        exit(1);
    }

    let path = dir
        .join("target")
        .join(KERNEL_TARGET)
        .join("release")
        .join("agent");

    if !path.exists() {
        eprintln!("[boot] agent binary missing at {}", path.display());
        exit(1);
    }

    path
}

fn accel_for_host() -> &'static str {
    if cfg!(windows) {
        "accel=whpx:tcg"
    } else if cfg!(target_os = "macos") {
        "accel=hvf:tcg"
    } else {
        "accel=kvm:tcg"
    }
}

fn run_qemu(image: &Path, headless: bool) {
    let Some(qemu) = find_qemu() else {
        eprintln!("[boot] qemu not found");
        eprintln!("       install it, or put qemu-system-x86_64 on PATH:");
        eprintln!("       winget install --id SoftwareFreedomConservancy.QEMU -e");
        exit(1);
    };

    println!("[boot] starting qemu — ctrl-a x to quit\n");

    let mut command = Command::new(qemu);
    if headless {
        command.args(["-display", "none"]);
    }

    let status = command
        // Hardware acceleration, falling back to emulation. Worth ~8x on the
        // boot path: 40s of pure emulation drops to ~5s, which is the
        // difference between a usable edit-run loop and an unusable one.
        // Named per platform — QEMU prints a warning for each accelerator it
        // does not recognise, so listing all three everywhere is just noise.
        .args(["-machine", accel_for_host()])
        .arg("-drive")
        .arg(format!("format=raw,file={}", image.display()))
        // COM1: the kernel's log, straight to this terminal.
        .args(["-serial", "stdio"])
        // COM2: the infer() transport. A listening socket the host bridge
        // connects to. wait=off so the machine boots whether or not a bridge
        // is there — infer() times out gracefully if nobody answers.
        .args([
            "-chardev",
            "socket,id=bridge,host=127.0.0.1,port=4555,server=on,wait=off",
        ])
        .args(["-serial", "chardev:bridge"])
        .args(["-m", "256M"])
        // Halt instead of looping forever on a triple fault.
        .arg("-no-reboot")
        .status();

    match status {
        Ok(s) if s.success() => {}
        Ok(s) => eprintln!("\n[boot] qemu exited: {s}"),
        Err(e) => {
            eprintln!("\n[boot] could not start qemu: {e}");
            exit(1);
        }
    }
}

/// boot/ lives one level below the workspace root.
fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("boot/ has no parent")
        .to_path_buf()
}
