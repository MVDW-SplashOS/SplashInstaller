//! splashos-install: the installer backend (see `--help`).

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let sys = splash_installer::sys::RealSys::default();
    std::process::exit(splash_installer::install::main(&sys, &args, &mut std::io::stdout()));
}
