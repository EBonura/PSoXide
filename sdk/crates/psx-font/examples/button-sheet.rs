//! Host export. Run with a new directory as the only argument.
//! Each file holds 16 consecutive square tiles in physical bit order.
//! See psx_font::buttons for the packed pixel layout and palette.
use psx_font::buttons::{Style, ALL, CLUT};
use std::path::PathBuf;
use std::{env, fs, io};

fn main() -> io::Result<()> {
    let dir = PathBuf::from(
        env::args_os()
            .nth(1)
            .expect("provide a new output directory"),
    );
    fs::create_dir(&dir)?;
    let words = |path: &str, data: &[u16]| {
        fs::write(
            dir.join(path),
            data.iter()
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<_>>(),
        )
    };
    words("colour.clut", &CLUT)?;
    for (name, style) in [("colour", Style::Colour), ("ink", Style::Ink)] {
        macro_rules! emit {
            ($size:literal, $tile:ident) => {
                let mut sheet = Vec::new();
                for button in ALL {
                    for row in button.$tile(style) {
                        sheet.extend_from_slice(&row);
                    }
                }
                words(&format!("{name}-{}.4bpp", $size), &sheet)?;
            };
        }
        emit!(12, px12);
        emit!(16, px16);
        emit!(24, px24);
        emit!(32, px32);
    }
    Ok(())
}
