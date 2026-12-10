//! The item-clone registry every server test runs with.
//!
//! The clone map (`newblades_content::install_clone_bases`) is a process-wide
//! first-call-wins `OnceLock`, and all server unit tests share one process. Two
//! tests installing different maps would make whichever ran first decide what the
//! other sees. So every test that needs clones calls [`install`], which installs
//! ONE map: the committed `deploy/static/newblades_content.json` plus the test-only
//! clones in `testdata/clone_sets_registry.json`, loaded through the production
//! loader (`newblades_content::load`: parse, validate against `parsed.json`, merge
//! into the item table, install).

use std::path::Path;
use std::sync::Once;

use blades_lib::game_data::GameData;
use blades_lib::game_data::newblades_content;
use serde_json::Value;

pub(crate) fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let read = |rel: &str| {
            std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
        };

        let mut reg: Value =
            serde_json::from_str(&read("deploy/static/newblades_content.json")).unwrap();
        let extra: Value =
            serde_json::from_str(include_str!("testdata/clone_sets_registry.json")).unwrap();
        reg["content"]
            .as_array_mut()
            .expect("committed registry has content")
            .extend(extra["content"].as_array().unwrap().iter().cloned());

        let path = std::env::temp_dir().join(format!(
            "nb-test-clone-registry-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, serde_json::to_string(&reg).unwrap()).unwrap();
        let mut game_data: GameData =
            serde_json::from_str(&read("deploy/static/parsed.json")).unwrap();
        let loaded = newblades_content::load(&path, &mut game_data);
        let _ = std::fs::remove_file(&path);
        let (reg, _added) = loaded
            .expect("test clone registry is valid")
            .expect("test clone registry was read");

        // The install is first-call-wins: prove it was THIS map that took, so a
        // stray install elsewhere fails loudly here instead of skewing a test.
        for (clone, base) in reg.clone_bases() {
            assert_eq!(
                newblades_content::base_template(clone),
                base,
                "clone {clone} not installed: another clone map was installed first"
            );
            assert!(game_data.items_template.contains_key(&clone));
        }
    });
}
