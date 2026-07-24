//! Build runner.
//!
//!   cargo run -p boot          build kernel + images
//!   cargo run -p boot -- run   ... and boot it in QEMU
//!
//! Two images are produced from one kernel binary: BIOS for QEMU and the
//! future web build, UEFI for real hardware. Building both from day one keeps
//! the real-hardware path free instead of expensive later.

use std::path::{Path, PathBuf};
use std::process::{exit, Command};

const KERNEL_TARGET: &str = "x86_64-unknown-none";

fn main() {
    let run = std::env::args().any(|a| a == "run");

    let workspace = workspace_root();
    let kernel = build_kernel(&workspace);

    let out = workspace.join("target");
    let bios = out.join("slider-bios.img");
    let uefi = out.join("slider-uefi.img");

    println!("[boot] writing images");
    bootloader::BiosBoot::new(&kernel)
        .create_disk_image(&bios)
        .expect("failed to create BIOS image");
    bootloader::UefiBoot::new(&kernel)
        .create_disk_image(&uefi)
        .expect("failed to create UEFI image");

    println!("       bios  {}", bios.display());
    println!("       uefi  {}", uefi.display());

    if run {
        run_qemu(&bios);
    } else {
        println!("[boot] pass `-- run` to boot it in QEMU");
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

fn run_qemu(image: &Path) {
    println!("[boot] starting qemu — ctrl-a x to quit\n");

    let status = Command::new("qemu-system-x86_64")
        // Hardware acceleration, falling back to emulation. Worth ~8x on the
        // boot path: 40s of pure emulation drops to ~5s, which is the
        // difference between a usable edit-run loop and an unusable one.
        // whpx = Windows, kvm = Linux, hvf = macOS.
        .args(["-machine", "accel=whpx:kvm:hvf:tcg"])
        .arg("-drive")
        .arg(format!("format=raw,file={}", image.display()))
        // Serial to the terminal: this is the kernel's only output until M3.5.
        .args(["-serial", "stdio"])
        .args(["-m", "256M"])
        // Halt instead of looping forever on a triple fault.
        .arg("-no-reboot")
        .status();

    match status {
        Ok(s) if s.success() => {}
        Ok(s) => eprintln!("\n[boot] qemu exited: {s}"),
        Err(e) => {
            eprintln!("\n[boot] could not start qemu: {e}");
            eprintln!("       is qemu-system-x86_64 on PATH?");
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
