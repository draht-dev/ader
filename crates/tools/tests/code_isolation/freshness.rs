//! Regressions at the boundary between the graph, its report and the working tree.

use super::*;

const REPORT: &str = ".planning/codebase/KG_REPORT.md";

fn stamp(path: &Path, time: SystemTime) {
    File::open(path).unwrap().set_modified(time).unwrap();
}

#[test]
fn a_new_report_does_not_make_an_edited_source_or_config_fresh() {
    for name in ["a.ts", "tsconfig.json"] {
        let dir = settled(&[("a.ts", TARGET)], &[("tsconfig.json", "{}")]);
        let root = dir.path();
        let (warm, _) = host(root, WORKER);
        call_in(&warm, 60).unwrap();
        fs::write(root.join(name), if name == "a.ts" { "export const x = 1" } else { "{ }" }).unwrap();
        fs::write(root.join(REPORT), "# regenerated").unwrap();
        stamp(&root.join(REPORT), later(60));
        stale(call_in(&warm, 60), name);
        let (cold, _) = host(root, WORKER);
        stale(call_in(&cold, 60), name);
    }
}
