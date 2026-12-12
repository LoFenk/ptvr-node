//! Publisher-local test ledger. No global mint or cross-publisher guarantee.
use crate::wire::*;
use anyhow::{Result, ensure};
use libp2p::PeerId;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use time::OffsetDateTime;

pub struct Store {
    db: Connection,
}
impl Store {
    pub fn open(dir: &Path) -> Result<Self> {
        // macOS aliases /var to /private/var. Resolve the profile parent once
        // while retaining NOFOLLOW on the actual database and its sidecars.
        #[cfg(unix)]
        let dir = dir.canonicalize()?;
        let path = dir.join("node.sqlite");
        #[cfg(unix)]
        {
            // SQLite bases sidecar permissions on the main file. Tighten older
            // profiles before opening the connection, including leftover WALs.
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)?;
            ensure!(file.metadata()?.is_file(), "invalid database file");
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            for suffix in ["-wal", "-shm", "-journal"] {
                match std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(dir.join(format!("node.sqlite{suffix}")))
                {
                    Ok(f) => {
                        ensure!(f.metadata()?.is_file(), "invalid SQLite sidecar");
                        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        let db = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::default() | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.execute_batch("PRAGMA journal_mode=WAL;
   CREATE TABLE IF NOT EXISTS balances (peer TEXT PRIMARY KEY, balance INTEGER NOT NULL CHECK(balance >= 0));
   CREATE TABLE IF NOT EXISTS payouts (buyer TEXT,stream TEXT,seq INTEGER,seller TEXT,bytes INTEGER, PRIMARY KEY(buyer,stream,seq));
   CREATE INDEX IF NOT EXISTS payouts_by_seller ON payouts(seller);
   CREATE TABLE IF NOT EXISTS allocations (sender TEXT,recipient TEXT,total INTEGER NOT NULL,PRIMARY KEY(sender,recipient));
   CREATE TABLE IF NOT EXISTS usage (month INTEGER PRIMARY KEY, up INTEGER NOT NULL,down INTEGER NOT NULL);
   CREATE TABLE IF NOT EXISTS profile (id INTEGER PRIMARY KEY,nick TEXT);
   CREATE VIRTUAL TABLE temp.idx USING fts5(id UNINDEXED,title,description,tags,nickname,tokenize='unicode61');
   CREATE TEMP TABLE labels(id TEXT, tag TEXT, PRIMARY KEY(id, tag));")?;
        Ok(Self { db })
    }
    pub fn nick(&self) -> Result<String> {
        Ok(self
            .db
            .query_row("SELECT nick FROM profile WHERE id=1", [], |r| r.get(0))
            .optional()?
            .unwrap_or_default())
    }
    pub fn set_nick(&self, name: &str) -> Result<()> {
        words(name, 48)?;
        self.db
            .execute("INSERT OR REPLACE INTO profile VALUES(1,?)", [name])?;
        Ok(())
    }
    pub fn update(&mut self, id: &str, c: Option<&Card>) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute("DELETE FROM idx WHERE id=?", [id])?;
        tx.execute("DELETE FROM labels WHERE id=?", [id])?;
        if let Some(card) = c {
            let i = &card.body.info;
            tx.execute(
                "INSERT INTO idx VALUES(?,?,?,?,?)",
                params![
                    id,
                    i.title,
                    i.description,
                    i.tags.join(" "),
                    card.body.nickname
                ],
            )?;
            for tag in &i.tags {
                tx.execute(
                    "INSERT OR IGNORE INTO labels VALUES(?,?)",
                    params![id, tag.to_lowercase()],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    pub fn search(&self, q: &str, tag: &str) -> Result<Vec<String>> {
        words(q, 256)?;
        words(tag, 32)?;
        let phrase = q
            .split_whitespace()
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" AND ");
        let filter = if phrase.is_empty() {
            "AND ?2='' ORDER BY id"
        } else {
            "AND idx MATCH ?2 ORDER BY rank,id"
        };
        let mut stmt=self.db.prepare(&format!("SELECT id FROM idx WHERE (?1='' OR id IN (SELECT id FROM labels WHERE tag=?1)) {filter} LIMIT 1000"))?;
        Ok(stmt
            .query_map(params![tag.to_lowercase(), phrase], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn balance(&self, id: &str, trial: u64) -> Result<u64> {
        Ok(self
            .db
            .query_row("SELECT balance FROM balances WHERE peer=?", [id], |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or(trial))
    }
    pub fn settle(&mut self, buyer: PeerId, r: &Receipt, trial: u64) -> Result<u64> {
        let buyer = buyer.to_string();
        ensure!(
            buyer != r.seller && r.bytes > 0 && r.bytes <= MAX as u64,
            "invalid transfer"
        );
        let tx = self.db.transaction()?;
        let old: Option<(String, u64)> = tx
            .query_row(
                "SELECT seller,bytes FROM payouts WHERE buyer=? AND stream=? AND seq=?",
                params![buyer, r.stream, r.seq],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((seller, n)) = old {
            ensure!(seller == r.seller && n == r.bytes, "conflicting receipt");
        } else {
            for who in [&buyer, &r.seller] {
                tx.execute(
                    "INSERT OR IGNORE INTO balances VALUES(?,?)",
                    params![who, trial],
                )?;
            }
            ensure!(
                tx.execute(
                    "UPDATE balances SET balance=balance-?1 WHERE peer=?2 AND balance>=?1",
                    params![r.bytes, buyer]
                )? == 1,
                "insufficient test credit"
            );
            tx.execute(
                "UPDATE balances SET balance=balance+? WHERE peer=?",
                params![r.bytes, r.seller],
            )?;
            tx.execute(
                "INSERT INTO payouts VALUES (?,?,?,?,?)",
                params![buyer, r.stream, r.seq, r.seller, r.bytes],
            )?;
        }
        tx.commit()?;
        self.balance(&buyer, trial)
    }
    pub fn earned(&self, peer: &str) -> Result<u64> {
        Ok(self.db.query_row(
            "SELECT coalesce(sum(bytes),0) FROM payouts WHERE seller=?",
            [peer],
            |r| r.get(0),
        )?)
    }
    pub fn allocate(&mut self, sender: PeerId, to: PeerId, total: u64, trial: u64) -> Result<u64> {
        ensure!(
            sender != to && (1..=1_000_000_000_000_000).contains(&total),
            "invalid allocation"
        );
        let (sender, to) = (sender.to_string(), to.to_string());
        let tx = self.db.transaction()?;
        let old: u64 = tx
            .query_row(
                "SELECT total FROM allocations WHERE sender=? AND recipient=?",
                params![sender, to],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let delta = total
            .checked_sub(old)
            .ok_or_else(|| anyhow::anyhow!("cannot reduce the lifetime total"))?;
        if delta > 0 {
            let earned: u64 = tx.query_row(
                "SELECT coalesce(sum(bytes),0) FROM payouts WHERE seller=?",
                [&sender],
                |r| r.get(0),
            )?;
            let sent: u64 = tx.query_row(
                "SELECT coalesce(sum(total),0) FROM allocations WHERE sender=?",
                [&sender],
                |r| r.get(0),
            )?;
            ensure!(
                earned.saturating_sub(sent) >= delta,
                "not enough earnings at this publisher"
            );
            ensure!(
                tx.execute(
                    "UPDATE balances SET balance=balance-?1 WHERE peer=?2 AND balance>=?1",
                    params![delta, sender]
                )? == 1,
                "insufficient available test bytes"
            );
            tx.execute(
                "INSERT OR IGNORE INTO balances VALUES(?,?)",
                params![to, trial],
            )?;
            tx.execute(
                "UPDATE balances SET balance=balance+? WHERE peer=?",
                params![delta, to],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO allocations VALUES(?,?,?)",
                params![sender, to, total],
            )?;
        }
        tx.commit()?;
        self.balance(&sender, trial)
    }
    fn month() -> i32 {
        let t = OffsetDateTime::now_utc();
        t.year() * 100 + t.month() as i32
    }
    pub fn usage(&self) -> Result<(u64, u64)> {
        Ok(self
            .db
            .query_row(
                "SELECT up,down FROM usage WHERE month=?",
                [Self::month()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or_default())
    }
    pub fn record(&self, up: u64, down: u64, cap: u64) -> Result<()> {
        let (u, d) = self.usage()?;
        ensure!(
            [u, d, up, down]
                .into_iter()
                .try_fold(0_u64, u64::checked_add)
                .is_some_and(|sum| sum <= cap),
            "monthly payload limit reached"
        );
        self.db.execute("INSERT INTO usage VALUES(?,?,?) ON CONFLICT(month) DO UPDATE SET up=up+excluded.up,down=down+excluded.down",params![Self::month(),up,down])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn restrict_old_and_new_ledger_files() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir()?;
        let main = dir.path().join("node.sqlite");
        let old = Store::open(dir.path())?;
        old.set_nick("private")?;
        drop(old);
        std::fs::set_permissions(&main, std::fs::Permissions::from_mode(0o644))?;
        let db = Store::open(dir.path())?;
        db.set_nick("test")?;
        for entry in std::fs::read_dir(dir.path())? {
            assert_eq!(entry?.metadata()?.permissions().mode() & 0o077, 0);
        }
        let other = tempfile::tempdir()?;
        symlink(&main, other.path().join("node.sqlite"))?;
        assert!(Store::open(other.path()).is_err());
        Ok(())
    }
    #[test]
    fn conserved_and_idempotent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = Store::open(dir.path())?;
        let buyer = PeerId::random();
        let seller = PeerId::random().to_string();
        let mut r = Receipt {
            stream: "demo".into(),
            seq: 1,
            digest: "digest".into(),
            bytes: 70,
            seller: seller.clone(),
            recipient: [1; 32],
            expires: 0,
        };
        assert_eq!(db.settle(buyer, &r, 100)?, 30);
        drop(db);
        let mut db = Store::open(dir.path())?;
        assert_eq!(db.settle(buyer, &r, 100)?, 30);
        assert_eq!(db.balance(&seller, 100)?, 170);
        r.seq += 1;
        assert!(db.settle(buyer, &r, 100).is_err());
        assert_eq!(db.balance(&seller, 100)?, 170);
        let relay = seller.parse::<PeerId>()?;
        let headset = PeerId::random();
        assert!(db.allocate(buyer, headset, 1, 100).is_err());
        assert!(db.allocate(relay, relay, 1, 100).is_err());
        assert_eq!(db.allocate(relay, headset, 50, 100)?, 120);
        drop(db);
        let mut db = Store::open(dir.path())?;
        assert_eq!(db.allocate(relay, headset, 50, 100)?, 120);
        assert!(db.allocate(relay, headset, 49, 100).is_err());
        assert!(db.allocate(relay, PeerId::random(), 21, 100).is_err());
        assert_eq!(db.allocate(relay, headset, 70, 100)?, 100);
        assert_eq!(db.balance(&headset.to_string(), 100)?, 170);
        assert!(db.allocate(headset, relay, 1, 100).is_err());
        r.seller = buyer.to_string();
        assert!(db.settle(buyer, &r, 100).is_err());
        db.record(20, 5, 25)?;
        assert!(db.record(0, 1, 25).is_err());
        Ok(())
    }
}
