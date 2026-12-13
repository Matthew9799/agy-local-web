use std::path::Path;

use anyhow::Result;
use rusqlite::Connection;

use super::Database;

impl Database {
    pub fn backup_sqlite_to_file(&self, dest: &Path) -> Result<()> {
        let src = self.conn();
        let mut dst = Connection::open(dest)?;
        let backup = rusqlite::backup::Backup::new(&src, &mut dst)?;
        backup.run_to_completion(50, std::time::Duration::from_millis(5), None)?;
        Ok(())
    }
}
