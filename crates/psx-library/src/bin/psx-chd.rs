//! `psx-chd make <cue> [chd]` writes a verified CHD copy of a BIN/CUE disc
//! (beside the cue when no output is given); `psx-chd verify <cue> <chd>`
//! checks an existing one sector by sector. Release pipelines install this
//! one binary so every game's CHD comes from the same writer and check.

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["make", cue] => psx_library::chd::make_beside(Path::new(cue)),
        ["make", cue, chd] => psx_library::chd::make(Path::new(cue), Path::new(chd))
            .map(|()| Path::new(chd).to_path_buf()),
        ["verify", cue, chd] => psx_library::chd::verify(Path::new(cue), Path::new(chd))
            .map(|()| Path::new(chd).to_path_buf()),
        _ => {
            eprintln!("usage: psx-chd make <cue> [chd] | psx-chd verify <cue> <chd>");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(chd) => {
            println!("{}", chd.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("psx-chd: {error}");
            ExitCode::FAILURE
        }
    }
}
