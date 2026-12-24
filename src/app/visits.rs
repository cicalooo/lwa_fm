//! The folders the user goes to, ranked by how often and how recently, so the
//! ones in daily use are a few letters away in the address bar and in the
//! command palette.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The most folders remembered.
const MAX_FOLDERS: usize = 300;
/// Once the visits add up to this, all count for less, so folders that are
/// not used any more make way.
const MAX_VISITS: f32 = 2_000.0;

const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;
const WEEK: u64 = 7 * DAY;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Visit {
    path: PathBuf,
    count: f32,
    /// In seconds since 1970.
    last: u64,
}

impl Visit {
    /// A recent visit counts for more than an old one.
    fn score(&self, now: u64) -> f32 {
        let weight = match now.saturating_sub(self.last) {
            0..HOUR => 4.0,
            HOUR..DAY => 2.0,
            DAY..WEEK => 0.5,
            _ => 0.25,
        };
        self.count * weight
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FolderVisits(Vec<Visit>);

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

impl FolderVisits {
    pub fn visit(&mut self, path: &Path) {
        self.visit_at(path, now());
    }

    fn visit_at(&mut self, path: &Path, now: u64) {
        if let Some(visit) = self.0.iter_mut().find(|visit| visit.path == path) {
            visit.count += 1.0;
            visit.last = now;
        } else {
            self.0.push(Visit {
                path: path.to_path_buf(),
                count: 1.0,
                last: now,
            });
        }
        if self.0.iter().map(|visit| visit.count).sum::<f32>() > MAX_VISITS {
            for visit in &mut self.0 {
                visit.count *= 0.5;
            }
        }
        if self.0.len() > MAX_FOLDERS {
            self.sort(now);
            // The folder just opened stays, however low it ranks.
            let newest = self.0.iter().position(|visit| visit.path == path);
            if let Some(newest) = newest.filter(|&index| index >= MAX_FOLDERS) {
                self.0.swap(newest, MAX_FOLDERS - 1);
            }
            self.0.truncate(MAX_FOLDERS);
        }
    }

    /// Forgets a folder that is gone.
    pub fn forget(&mut self, path: &Path) {
        self.0.retain(|visit| visit.path != path);
    }

    fn sort(&mut self, now: u64) {
        self.0.sort_by(|a, b| b.score(now).total_cmp(&a.score(now)));
    }

    /// The folders, the ones most in use first.
    pub fn ranked(&self) -> Vec<PathBuf> {
        let mut visits = self.clone();
        visits.sort(now());
        visits.0.into_iter().map(|visit| visit.path).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{DAY, FolderVisits, MAX_FOLDERS, WEEK};
    use std::path::Path;

    fn order(visits: &FolderVisits, now: u64) -> Vec<String> {
        let mut visits = visits.clone();
        visits.sort(now);
        visits
            .0
            .iter()
            .map(|visit| visit.path.display().to_string())
            .collect()
    }

    #[test]
    fn often_and_recently_opened_folders_come_first() {
        let mut visits = FolderVisits::default();
        let now = 10 * WEEK;
        for _ in 0..5 {
            visits.visit_at(Path::new("/old"), now - 2 * WEEK);
        }
        for _ in 0..3 {
            visits.visit_at(Path::new("/daily"), now - DAY / 2);
        }
        visits.visit_at(Path::new("/once"), now);
        assert_eq!(order(&visits, now), ["/daily", "/once", "/old"]);
        visits.forget(Path::new("/daily"));
        assert_eq!(order(&visits, now), ["/once", "/old"]);
    }

    #[test]
    fn the_list_stays_small_and_keeps_the_newest_folder() {
        let mut visits = FolderVisits::default();
        for index in 0..MAX_FOLDERS {
            let folder = format!("/folder/{index}");
            visits.visit_at(Path::new(&folder), WEEK);
            visits.visit_at(Path::new(&folder), WEEK);
        }
        visits.visit_at(Path::new("/new"), WEEK);
        let order = order(&visits, WEEK);
        assert_eq!(order.len(), MAX_FOLDERS);
        assert!(order.contains(&"/new".to_owned()));
    }
}
