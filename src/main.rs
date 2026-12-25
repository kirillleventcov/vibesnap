//! `vibesnap` is `vs` under its full name. It runs the `vs` installed next to it
//! instead of being a second copy of the whole program.

use std::os::unix::process::CommandExt;
use std::process::Command;

fn main() {
    let mut args = std::env::args_os();
    let name = args.next().unwrap_or_else(|| "vibesnap".into());
    let error = match std::env::current_exe() {
        Ok(exe) => {
            let vs = exe.with_file_name("vs");
            let error = Command::new(&vs).arg0(name).args(args).exec();
            format!("cannot run {}: {error}", vs.display())
        }
        Err(error) => format!("cannot find the vs binary: {error}"),
    };
    eprintln!("vibesnap: {error}\nReinstall both with: cargo install vibesnap");
    std::process::exit(1);
}
