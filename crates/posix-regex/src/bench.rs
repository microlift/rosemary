use test::{black_box, Bencher};

use crate::PosixRegexBuilder;

const PATTERN: &[u8] = br"^([[:alpha:]]+)[[:space:]]+([[:digit:]]+)$";
const INPUT: &[u8] = b"rosemary 42";

#[bench]
fn compile_pattern(b: &mut Bencher) {
    b.iter(|| {
        let regex = PosixRegexBuilder::new(black_box(PATTERN))
            .with_default_classes()
            .extended(true)
            .compile()
            .unwrap();
        black_box(regex);
    });
}

#[bench]
fn match_pattern(b: &mut Bencher) {
    let regex = PosixRegexBuilder::new(PATTERN)
        .with_default_classes()
        .extended(true)
        .compile()
        .unwrap();

    b.iter(|| {
        black_box(regex.matches(black_box(INPUT), Some(1)));
    });
}
