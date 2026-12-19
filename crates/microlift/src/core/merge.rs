//! Joins a split region's functions into one [`LiftedCode`] ([`crate::core::split`]).
//!
//! Each function was lifted alone, so each numbered its own externals; here they are renamed
//! into one table for the region. Link cells need none of that: the parts were handed the
//! cells already assigned.

use cranelift_codegen::ir::{Function, UserExternalName, UserExternalNameRef, UserFuncName};

use super::sidestack::PAD_NAMESPACE;
use super::{DataObject, HelperFunction, LiftedCode, without_ranges};
use crate::core::symbol::{DataImport, HostImport};

/// Namespace in which a router names a part, by index, until [`merge`] renumbers it.
pub(super) const PART_NAMESPACE: u32 = 2;

/// What a function's external name stands for, as an index into the region's tables.
#[derive(Clone, Copy)]
enum External {
    Import(usize),
    Helper(usize),
    Cells,
    Table(usize),
    DataImport(usize),
    Part(usize),
}

#[derive(Default)]
struct Externals {
    imports: Vec<HostImport>,
    helpers: Vec<HelperFunction>,
    tables: Vec<DataObject>,
    data_imports: Vec<DataImport>,
}

/// The index of the item `same` accepts, adding `item` if there is none; `None` if the one
/// there `conflicts` with it.
fn intern<T>(
    items: &mut Vec<T>,
    item: T,
    same: impl Fn(&T, &T) -> bool,
    conflicts: impl Fn(&T, &T) -> bool,
) -> Option<usize> {
    match items.iter().position(|known| same(known, &item)) {
        Some(index) => (!conflicts(&items[index], &item)).then_some(index),
        None => {
            items.push(item);
            Some(items.len() - 1)
        }
    }
}

impl Externals {
    /// Takes in what `code` names, and returns what each of its names now stands for.
    fn adopt(&mut self, code: &mut LiftedCode) -> Option<Vec<(UserExternalNameRef, External)>> {
        let mut functions = Vec::new();
        for import in std::mem::take(&mut code.imports) {
            functions.push(External::Import(intern(
                &mut self.imports,
                import,
                |a, b| a.symbol == b.symbol,
                |a, b| a.address != b.address || a.signature != b.signature,
            )?));
        }
        for helper in std::mem::take(&mut code.helpers) {
            functions.push(External::Helper(intern(
                &mut self.helpers,
                helper,
                |a, b| a.name == b.name,
                |_, _| false,
            )?));
        }
        let mut data = Vec::new();
        if !code.link_sites.is_empty() {
            data.push(External::Cells);
        }
        for table in std::mem::take(&mut code.data_objects) {
            data.push(External::Table(intern(
                &mut self.tables,
                table,
                |a, b| a.name == b.name,
                |_, _| false,
            )?));
        }
        for import in std::mem::take(&mut code.data_imports) {
            data.push(External::DataImport(intern(
                &mut self.data_imports,
                import,
                |a, b| a.target == b.target,
                |a, b| a.address != b.address,
            )?));
        }
        let names = code.func.params.user_named_funcs().iter();
        names
            // A pad is named by its cell, which the parts agree on.
            .filter(|(_, name)| name.namespace != PAD_NAMESPACE)
            .map(|(name_ref, name)| {
                let index = name.index as usize;
                let external = match name.namespace {
                    0 => *functions.get(index)?,
                    1 => *data.get(index)?,
                    PART_NAMESPACE => External::Part(index),
                    _ => return None,
                };
                Some((name_ref, external))
            })
            .collect()
    }

    /// The final name, in the order every backend declares things.
    fn name(&self, external: External, cells: bool) -> UserExternalName {
        let functions = self.imports.len();
        let router = functions + self.helpers.len();
        let tables = cells as usize;
        let (namespace, index) = match external {
            External::Import(i) => (0, i),
            External::Helper(i) => (0, functions + i),
            External::Part(i) => (0, router + 1 + i),
            External::Cells => (1, 0),
            External::Table(i) => (1, tables + i),
            External::DataImport(i) => (1, tables + self.tables.len() + i),
        };
        UserExternalName {
            namespace,
            index: index as u32,
        }
    }
}

/// `router` and `parts` as one region covering what `planned` does; `routes` pairs each
/// resume point, ascending, with its part.
///
/// `None` if two functions bind one name to different things.
pub(super) fn merge(
    planned: LiftedCode,
    router: LiftedCode,
    parts: Vec<LiftedCode>,
    routes: &[(u64, u32)],
) -> Option<LiftedCode> {
    let link_sites = parts.last()?.link_sites.clone();
    let cells = !link_sites.is_empty();
    let mut live_immediates = Vec::new();
    let mut import_decisions = planned.import_decisions;

    let mut externals = Externals::default();
    let mut functions: Vec<(Function, Vec<(UserExternalNameRef, External)>)> = Vec::new();
    let mut fault_points = Vec::new();
    for mut code in std::iter::once(router).chain(parts) {
        let names = externals.adopt(&mut code)?;
        live_immediates.extend(code.live_immediates);
        fault_points.push(code.fault_points.into_iter().next().unwrap_or_default());
        import_decisions.extend(code.import_decisions);
        functions.push((code.func, names));
    }
    // Stable, so the planner's answer, which shaped the parts, is the one kept.
    import_decisions.sort_by_key(|&(va, _)| va);
    import_decisions.dedup_by_key(|&mut (va, _)| va);

    let mut functions = functions.into_iter().map(|(mut func, names)| {
        for (name_ref, external) in names {
            let name = externals.name(external, cells);
            func.params.reset_user_func_name(name_ref, name);
        }
        func
    });
    let func = functions.next()?;
    let parts = functions.collect();

    let mut helpers = externals.helpers;
    for (i, helper) in helpers.iter_mut().enumerate() {
        helper.func.name = UserFuncName::user(0, (externals.imports.len() + i) as u32);
    }
    Some(LiftedCode {
        func,
        parts,
        resume_parts: routes.iter().map(|&(_, part)| part).collect(),
        resume_points: routes.iter().map(|&(pc, _)| pc).collect(),
        lift_base: planned.lift_base,
        imports: externals.imports,
        data_imports: externals.data_imports,
        import_decisions,
        helpers,
        source_map: planned.source_map,
        covered: without_ranges(planned.covered, live_immediates),
        data_dependencies: planned.data_dependencies,
        link_sites,
        data_objects: externals.tables,
        fault_points,
        ..LiftedCode::from_function(Function::new())
    })
}
