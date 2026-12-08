//! Dump the regions of an AOT cache file (`.rmc`) that hold given guest addresses.
//!
//! ```sh
//! cargo run --release -p rosemary --example rmcdump -- <file.rmc> <file va>...
//! ```
//!
//! Addresses are the image's own (unslid) addresses. Each region is printed as a
//! `REGION` line, one `MAP start end guest_va` line per host range, and its code as
//! hex on a `CODE` line; `tools/rosetta-aot/rmc-annotate.py` disassembles that.

use microlift::image::file::View;

/// Rosemary's data beside Microlift's image; see `aot::file::Embedded`.
const MAGIC: &[u8; 8] = b"RMAOTv4\0";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((path, vas)) = args.split_first() else {
        eprintln!("usage: rmcdump <file.rmc> <file va>...");
        std::process::exit(2);
    };
    let bytes = std::fs::read(path).expect("read the cache file");
    let view = View::parse(&bytes).expect("a cache file");
    let user = view.user();
    assert_eq!(&user[..MAGIC.len()], MAGIC, "not a Rosemary cache file");
    let lift_slide = u64::from_le_bytes(user[8..16].try_into().expect("eight bytes"));
    println!(
        "# source {} lift_slide {lift_slide:#x} regions {}",
        String::from_utf8_lossy(&user[24..]),
        view.region_count()
    );

    let sites = view.sites().expect("import sites");
    let regions: Vec<_> = (0..view.region_count())
        .map(|i| {
            let record = view.record(i).expect("a region record");
            let (meta, _) = view.meta(&record, &sites).expect("region metadata");
            (i, record, meta)
        })
        .collect();
    let text = view.text();
    for va in vas {
        let va = u64::from_str_radix(va.trim_start_matches("0x"), 16).expect("a hex address");
        let lifted = va.wrapping_add(lift_slide);
        let unslid = |at: u64| at.wrapping_sub(lift_slide);
        for (i, record, meta) in &regions {
            let holds = meta.map.ranges().iter().any(|r| r.guest_va == lifted);
            if !holds || !meta.covered.iter().any(|r| r.contains(&lifted)) {
                continue;
            }
            let resume: Vec<String> = meta
                .resume_points
                .iter()
                .map(|&pc| format!("{:#x}", unslid(pc)))
                .collect();
            println!(
                "REGION {i} file_va {va:#x} base {:#x} code_len {} entry {} link_target {} \
                 direct_entries {:?} resume {resume:?}",
                unslid(meta.lift_base),
                record.code_len,
                record.entry,
                record.link_target,
                meta.direct_entries,
            );
            for r in meta.map.ranges() {
                println!("MAP {} {} {:#x}", r.start, r.end, unslid(r.guest_va));
            }
            let code = &text[record.code as usize..(record.code + record.code_len) as usize];
            let hex: String = code.iter().map(|b| format!("{b:02x}")).collect();
            println!("CODE {hex}");
        }
    }
}
