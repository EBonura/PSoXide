# CHD package

Makes the CHD twin of a staged single-disc package in the job that built it.
The action builds `psx-chd` (crates/psx-library) from the SDK commit it is
pinned at, so every game's CHD comes from one writer, and the writer reopens
the file and compares every sector with the bin before keeping it.

    - uses: EBonura/PSoXide/.github/actions/chd@<full sha>
      with:
        package-dir: build/itch
        out-dir: build/itch-chd

The output holds `<stem>.chd` and every other file of the package (README,
licences, VERSION.txt); publish it with `itch-publish` on the `psx-chd`
channel. Only for games whose data we may distribute: ports built from a
player's own disc make their CHD on the player's machine (psx_library::chd).
