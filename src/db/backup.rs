use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, OpenFlags};

use super::Database;

impl Database {
    pub fn backup_sqlite_to_file(&self, dest: &Path) -> Result<()> {
        let src = Connection::open_with_flags(
            self.db_path(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        src.execute_batch("PRAGMA busy_timeout=5000;")?;
        let mut dst = Connection::open(dest)?;
        dst.execute_batch("PRAGMA busy_timeout=5000;")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o600));
        }
        let backup = rusqlite::backup::Backup::new(&src, &mut dst)?;
        backup.run_to_completion(50, std::time::Duration::from_millis(5), None)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
}
