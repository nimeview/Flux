//! Compiles programs for the browser, for `scripts/check-web.sh`:
//! `pack OUT FILE...` writes `OUT/<n>.flxc` for the n-th file and prints `n`,
//! whether it has a `main`, and the file; files the target refuses are left out.

use std::path::{Path, PathBuf};

fn main() {
    let mut args = std::env::args().skip(1);
    let out = PathBuf::from(args.next().expect("the folder to write to"));
    flux_std::set_target(flux_std::Target::Web);
    for (n, file) in args.enumerate() {
        let Ok(built) = flux_driver::build_file(Path::new(&file)) else {
            continue;
        };
        let has_main = built
            .program
            .functions
            .iter()
            .any(|f| f.name.as_str() == "main" && f.params.is_empty());
        std::fs::write(
            out.join(format!("{n}.flxc")),
            flux_driver::serialize_program(&built.program),
        )
        .expect("the folder can be written to");
        println!("{n}\t{has_main}\t{file}");
    }
}
