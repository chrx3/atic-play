//! `play-adapter-check`: conformance checker for Atic Play adapters.
//!
//! Usage: `play-adapter-check <adapter-folder> [--json] [--quick]`
//!
//! It validates the manifest strictly, launches the adapter with the same clean
//! environment and limits as the host (WITHOUT asking for consent: this is an author
//! tool, and it says so), handshakes and probes every declared capability. It exits
//! non-zero when any check fails.

use std::path::PathBuf;

use play_external::check::{CheckOptions, run_check};

fn usage() -> ! {
    eprintln!("Uso: play-adapter-check <carpeta-del-adaptador> [--json] [--quick]");
    eprintln!("  --json:  informe en JSON (para CI)");
    eprintln!("  --quick: omite los sondeos lentos (Range y cancelación)");
    std::process::exit(2);
}

fn main() {
    let mut folder: Option<PathBuf> = None;
    let mut json = false;
    let mut quick = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--json" => json = true,
            "--quick" => quick = true,
            "--help" | "-h" => usage(),
            other if other.starts_with('-') => {
                eprintln!("Opción desconocida: {other}");
                usage();
            }
            other => {
                if folder.is_some() {
                    usage();
                }
                folder = Some(PathBuf::from(other));
            }
        }
    }
    let Some(folder) = folder else { usage() };
    let report = run_check(&folder, CheckOptions::new(quick));
    if json {
        println!("{}", serde_json::to_string_pretty(&report.to_json()).unwrap_or_default());
    } else {
        print!("{}", report.human());
    }
    if !report.passes() {
        std::process::exit(1);
    }
}
