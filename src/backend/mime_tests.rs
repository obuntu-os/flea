use super::*;

// Sample input, rows copied from /usr/share/mime/globs2: "weight:type:glob", with an optional 4th flag field.
const GLOB_ROWS: &str = concat!(
    "50:image/jpeg:*.jpg\n",
    "50:image/jpeg:*.jpeg\n",
    "50:text/plain:*.txt\n",
    "50:video/mp4:*.mp4\n",
    "50:application/pdf:*.pdf\n",
    "50:application/x-compressed-tar:*.tar.gz\n",
    "50:application/gzip:*.gz\n",
    "50:text/x-makefile:makefile\n",
);

// A fixture database rather than this box's own, because update-mime-database merges /usr/share/mime/packages and an installed application can add or reassign a glob.
fn db() -> Db {
    Db::from_str(GLOB_ROWS)
}

#[test]
fn simple_extensions_resolve() {
    let d = db();
    assert_eq!(d.lookup("holiday.jpg"), Some("image/jpeg"));
    assert_eq!(d.lookup("notes.txt"), Some("text/plain"));
    assert_eq!(d.lookup("clip.mp4"), Some("video/mp4"));
    assert_eq!(d.lookup("paper.pdf"), Some("application/pdf"));
}

#[test]
fn the_longer_extension_wins() {
    let d = db();
    assert_eq!(
        d.lookup("archive.tar.gz"),
        Some("application/x-compressed-tar")
    );
    assert_ne!(d.lookup("archive.tar.gz"), d.lookup("blob.gz"));
}

#[test]
fn matching_ignores_case() {
    let d = db();
    assert_eq!(d.lookup("HOLIDAY.JPG"), Some("image/jpeg"));
}

#[test]
fn literal_names_resolve_without_an_extension() {
    let d = db();
    assert_eq!(d.lookup("makefile"), Some("text/x-makefile"));
}

#[test]
fn an_unknown_extension_is_none_not_a_guess() {
    let d = db();
    assert_eq!(d.lookup("thing.zzzznotreal"), None);
    assert_eq!(d.lookup("noextension"), None);
}

#[test]
fn a_dotfile_is_not_an_extension() {
    let d = db();
    assert_eq!(d.lookup(".bashrc"), None);
    assert_eq!(d.lookup(".jpg"), None);
}

#[test]
fn the_cs_flag_is_a_field_not_part_of_the_glob() {
    let text = concat!(
        "50:image/jpeg:*.jpg\n",
        "50:text/x-c++src:*.C:cs\n",
        "50:text/x-c++src:*.C\n",
        "50:text/x-csrc:*.c:cs\n",
        "50:text/x-csrc:*.c\n",
    );
    let d = Db::from_str(text);
    assert_eq!(d.lookup("foo.c"), Some("text/x-csrc"));
    assert_eq!(d.lookup("foo.C"), Some("text/x-c++src"));
    assert_eq!(d.lookup("HOLIDAY.JPG"), Some("image/jpeg"));
}

#[test]
fn a_non_ascii_name_resolves_instead_of_panicking() {
    let d = db();
    assert_eq!(d.lookup("caf\u{e9}.txt"), Some("text/plain"));
    assert_eq!(d.lookup("\u{5199}\u{771f}.jpg"), Some("image/jpeg"));
}

#[test]
fn a_name_that_grows_when_lowercased_still_resolves() {
    let d = db();
    // U+0130 lowercases to two code points, so the lowered copy is a byte longer than the name.
    assert_eq!(d.lookup("\u{130}.txt"), Some("text/plain"));
}

// Issue 89, nixfred: a search row is a path relative to the base, and the by-name globs are keyed
// on bare names, so a nested Makefile read as Data while the same file listed directly did not.
#[test]
fn a_row_below_the_base_is_looked_up_by_its_own_name() {
    let d = db();
    assert_eq!(
        d.lookup("src/Makefile"),
        d.lookup("Makefile"),
        "the by-name glob is keyed on the name"
    );
    assert_eq!(
        d.lookup("src/notes.txt"),
        Some("text/plain"),
        "and a suffix below the base still resolves"
    );
    // A dot in a directory component is not this file's extension, and a leading dot below the
    // base is a hidden file the same as one at the top, which an offset-zero test used to miss.
    assert_eq!(
        d.lookup("v1.2/notes"),
        None,
        "a directory's own dot offers no suffix"
    );
    assert_eq!(
        d.lookup("src/.jpg"),
        None,
        "a hidden file below the base is still hidden"
    );
    assert_eq!(
        d.lookup("v1.2/holiday.jpg"),
        Some("image/jpeg"),
        "and the real suffix is still read"
    );
}

#[test]
fn a_missing_database_is_empty_not_a_panic() {
    let d = Db::from_str("");
    assert_eq!(d.lookup("holiday.jpg"), None);
}

#[test]
fn dxf_falls_back_when_globs_miss_or_claim_octet_stream() {
    let d = db();
    assert_eq!(d.lookup("plan.dxf"), Some("image/vnd.dxf"));
    assert_eq!(d.lookup("PLAN.DXF"), Some("image/vnd.dxf"));
    assert_eq!(d.lookup("dir/plan.Dxf"), Some("image/vnd.dxf"));
    assert_eq!(d.lookup(".dxf"), None);
    let octet = Db::from_str("50:application/octet-stream:*.dxf\n");
    assert_eq!(octet.lookup("plan.dxf"), Some("image/vnd.dxf"));
}

// The only test here that reads this box's own database, and it asserts that a real globs2 parses into answers, never which answer.
#[test]
fn the_live_database_parses_into_answers() {
    let d = Db::load();
    assert!(d.lookup("notes.txt").is_some());
    assert!(d.lookup("holiday.jpg").is_some());
    assert_eq!(d.lookup("thing.zzzznotreal"), None);
}

#[test]
fn partial_user_table_keeps_system_types_and_respects_weight_and_precedence() {
    let user = "50:application/x-abc689:*.abc689\n50:text/x-user-tie:*.tie\n40:text/x-user-light:*.heavy\n";
    let system = "50:image/png:*.png\n50:text/x-sys-tie:*.tie\n80:text/x-sys-heavy:*.heavy\n";
    let db = Db::from_sources([user, system]);
    assert_eq!(db.lookup("doc.abc689"), Some("application/x-abc689"));
    assert_eq!(db.lookup("photo.png"), Some("image/png"));
    assert_eq!(db.lookup("same.tie"), Some("text/x-user-tie"));
    assert_eq!(db.lookup("win.heavy"), Some("text/x-sys-heavy"));
}

#[test]
fn fast_reject_masks_preserve_long_and_non_ascii_globs_and_unicode_folding() {
    let long_name = format!("{}.txt", "a".repeat(70));
    let long_cs = format!(".{}", "Z".repeat(70));
    let table = format!(
        "50:text/x-long-whole:{long_name}\n\
         50:text/x-utf8-whole:café.txt\n\
         50:text/x-ascii-k:k.txt\n\
         50:text/x-ascii-s:s.txt\n\
         50:text/x-long-cs:*{long_cs}:cs\n\
         50:text/x-utf8-cs:*.Ü:cs\n\
         50:text/plain:*.txt\n"
    );
    let db = Db::from_str(&table);
    assert_eq!(db.lookup(&long_name), Some("text/x-long-whole"));
    assert_eq!(
        db.lookup(&long_name.to_ascii_uppercase()),
        Some("text/x-long-whole")
    );
    assert_eq!(db.lookup("CAFÉ.TXT"), Some("text/x-utf8-whole"));
    // Kelvin sign U+212A lowercases to ASCII 'k'; non-ASCII names must never skip whole-name lookup.
    let ascii_only = Db::from_str("50:text/x-ascii-k:k.txt\n50:text/plain:*.txt\n");
    assert_eq!(ascii_only.lookup("\u{212A}.txt"), Some("text/x-ascii-k"));
    assert_eq!(ascii_only.lookup("other.txt"), Some("text/plain"));
    // Long and non-ASCII cs suffixes must bypass the 64-byte ASCII mask.
    let long_cs_file = format!("doc{long_cs}");
    let long_cs_lower = format!("doc{}", long_cs.to_ascii_lowercase());
    assert_eq!(db.lookup(&long_cs_file), Some("text/x-long-cs"));
    assert_eq!(db.lookup(&long_cs_lower), None);
    assert_eq!(db.lookup("doc.Ü"), Some("text/x-utf8-cs"));
    assert_eq!(db.lookup("doc.ü"), None);
}

#[test]
fn packed_lookup_matches_direct_with_lower_across_edge_names() {
    let table = "\
50:text/x-csrc:*.c:cs\n\
50:text/x-c++src:*.C:cs\n\
50:application/x-compressed-tar:*.tar.gz\n\
50:application/gzip:*.gz\n\
50:text/x-cmake:CMakeLists.txt\n\
50:text/plain:*.txt\n\
50:text/x-dotfile:.hidden.cfg\n\
50:text/x-cfg:*.cfg\n\
50:application/octet-stream:*.dxf\n";
    let db = Db::from_str(table);
    let cases = [
        "main.c",
        "main.C",
        "MAIN.C",
        "archive.tar.gz",
        "archive.TAR.GZ",
        "CMakeLists.txt",
        "cmakelists.txt",
        "dir.v1/CMakeLists.txt",
        "dir.v1/other.txt",
        ".hidden.cfg",
        ".HIDDEN.CFG",
        ".other.cfg",
        ".txt",
        "plain",
        "plan.dxf",
        "PLAN.DXF",
        "photo.cr2",
        "café.tar.gz",
        "dir/sub/a.b.c",
        "a.unknown",
    ];
    for name in cases {
        let shown = flea::bytename::display(last_component(name));
        let reference = with_lower(&shown, |lower| {
            db.by_whole_name(&shown, lower)
                .or_else(|| db.by_extension(&shown, lower))
        });
        assert_eq!(db.lookup(name), reference, "Db::lookup mismatch on {name}");
    }
}
