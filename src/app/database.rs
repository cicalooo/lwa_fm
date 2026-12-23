//! The on-disk database behind the open history and the chosen thumbnails.
use std::sync::LazyLock;

pub static DATABASE: LazyLock<sled::Db> = LazyLock::new(|| {
    let path = crate::paths::project_dirs().expect("");
    if !path.data_dir.exists() {
        std::fs::create_dir_all(&path.data_dir).expect("Failed to create data directory");
    }
    let dir = path.data_dir.join("dirs");
    // Another running copy of the app holds the database's lock. This copy
    // then keeps its records only for as long as it runs.
    let database = sled::open(&dir).unwrap_or_else(|error| {
        log::warn!(
            "Database at {} unavailable ({error}); using a temporary one",
            dir.display()
        );
        sled::Config::new()
            .temporary(true)
            .open()
            .expect("Failed to open a temporary database")
    });
    // Older versions cached folder listings in the default tree.
    if !database.is_empty()
        && let Err(error) = database.clear()
    {
        log::warn!("Could not remove old cached listings: {error}");
    }
    database
});
