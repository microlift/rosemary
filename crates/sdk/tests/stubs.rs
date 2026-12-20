use std::collections::BTreeMap;

use sdk::stubs::STUBS;

/// Where Rosemary's own runtime says a symbol lives, a stub must agree.
#[test]
fn stubs_agree_with_the_runtime_on_where_a_symbol_lives() {
    let mut checked = 0;
    for stub in STUBS {
        for symbol in stub.symbols {
            if let Some(library) = darwin::library_of(symbol) {
                assert_eq!(library, stub.install_name, "{symbol}");
                checked += 1;
            }
        }
    }
    assert_ne!(
        checked, 0,
        "the runtime attributed none of the stubs' symbols"
    );
}

#[test]
fn no_symbol_is_exported_by_two_libraries() {
    let mut owner = BTreeMap::new();
    let generated = sdk::libraries();
    let all = STUBS
        .iter()
        .flat_map(|stub| {
            stub.symbols
                .iter()
                .map(|s| (stub.install_name, s.to_string()))
        })
        .chain(generated.iter().flat_map(|library| {
            library
                .symbols
                .iter()
                .map(|s| (library.install_name, s.clone()))
        }));
    for (library, symbol) in all {
        if let Some(other) = owner.insert(symbol.clone(), library) {
            assert_eq!(other, library, "{symbol}");
        }
    }
}

#[test]
fn every_stub_has_its_own_path() {
    let mut paths: Vec<&str> = STUBS.iter().map(|stub| stub.path).collect();
    paths.sort_unstable();
    let count = paths.len();
    paths.dedup();
    assert_eq!(paths.len(), count);
}
