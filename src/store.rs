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
   CREATE TABLE IF NOT EXISTS wallet_debits (issuer TEXT,stream TEXT,seq INTEGER,bytes INTEGER NOT NULL,PRIMARY KEY(issuer,stream,seq));
   CREATE TABLE IF NOT EXISTS wallet_income (issuer TEXT PRIMARY KEY,amount INTEGER NOT NULL);
   CREATE INDEX IF NOT EXISTS allocations_by_recipient ON allocations(recipient);
   CREATE TABLE IF NOT EXISTS seeds (address TEXT PRIMARY KEY);
   CREATE TABLE IF NOT EXISTS profile (id INTEGER PRIMARY KEY,nick TEXT);
   CREATE VIRTUAL TABLE temp.idx USING fts5(id UNINDEXED,title,description,tags,nickname,tokenize='unicode61');
   CREATE TEMP TABLE labels(id TEXT, tag TEXT, PRIMARY KEY(id, tag));")?;
        // Keep lookup cost independent of stream duration. Backfill once for
        // existing profiles, then update totals in the same transaction as the
        // unique receipt. An ignored retry never runs an insert trigger.
        db.execute_batch("BEGIN IMMEDIATE;
            CREATE TABLE IF NOT EXISTS earned_totals (peer TEXT PRIMARY KEY, amount INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS debit_totals (issuer TEXT PRIMARY KEY, amount INTEGER NOT NULL);")?;
        if db.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))? == 0 {
            // Older profiles have only lifetime totals. Preserve their current
            // balance once, then freeze the funding split at each new debit.
            db.execute_batch("
                DROP TRIGGER IF EXISTS receipt_totals;
                DROP TRIGGER IF EXISTS debit_update;
                INSERT OR REPLACE INTO earned_totals SELECT seller,sum(bytes) FROM payouts GROUP BY seller;
                INSERT OR REPLACE INTO debit_totals SELECT issuer,sum(bytes) FROM wallet_debits GROUP BY issuer;
                ALTER TABLE wallet_debits ADD COLUMN seller TEXT;
                ALTER TABLE debit_totals ADD COLUMN starter INTEGER NOT NULL DEFAULT 0;
                UPDATE debit_totals SET starter=max(0,amount-coalesce(
                    (SELECT amount FROM wallet_income WHERE issuer=debit_totals.issuer),0));

                CREATE TABLE relay_spent (peer TEXT PRIMARY KEY, amount INTEGER NOT NULL);
                CREATE VIEW transferable AS
                    SELECT e.peer, max(0, e.amount - coalesce(r.amount,0) -
                        (SELECT coalesce(sum(total),0) FROM allocations WHERE sender=e.peer)) AS amount
                    FROM earned_totals e LEFT JOIN relay_spent r USING(peer);
                INSERT INTO relay_spent
                    SELECT t.peer,min(t.amount,sum(p.bytes)) FROM transferable t
                    JOIN payouts p ON t.peer=p.buyer GROUP BY t.peer;

                CREATE TRIGGER receipt_totals AFTER INSERT ON payouts BEGIN
                    INSERT INTO relay_spent SELECT peer,min(amount,NEW.bytes)
                        FROM transferable WHERE peer=NEW.buyer AND amount>0
                        ON CONFLICT(peer) DO UPDATE SET amount=amount+excluded.amount;
                    INSERT INTO earned_totals VALUES(NEW.seller,NEW.bytes)
                        ON CONFLICT(peer) DO UPDATE SET amount=amount+NEW.bytes;
                END;
                CREATE TRIGGER debit_update AFTER INSERT ON wallet_debits BEGIN
                    INSERT INTO debit_totals(issuer,amount) VALUES(NEW.issuer,NEW.bytes)
                        ON CONFLICT(issuer) DO UPDATE SET amount=amount+NEW.bytes;
                    UPDATE debit_totals SET starter=max(starter,amount-coalesce(
                        (SELECT amount FROM wallet_income WHERE issuer=NEW.issuer),0))
                        WHERE issuer=NEW.issuer;
                END;
                PRAGMA user_version=1;")?;
        }
        db.execute_batch("COMMIT")?;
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
            !r.lan && buyer != r.seller && r.bytes > 0 && r.bytes <= MAX as u64,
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
            "SELECT coalesce((SELECT amount FROM earned_totals WHERE peer=?),0)",
            [peer],
            |r| r.get(0),
        )?)
    }
    // Only a publisher's OWN earnings and allocations are usable there. Never
    // add the per-publisher initial balances together into a global mint.
    pub fn income(&self, id: &str) -> Result<u64> {
        Ok(self.db.query_row(
            "SELECT (SELECT coalesce((SELECT amount FROM earned_totals WHERE peer=?1),0))
              + (SELECT coalesce(sum(total),0) FROM allocations WHERE recipient=?1)
              - (SELECT coalesce(sum(total),0) FROM allocations WHERE sender=?1)",
            [id],
            |r| r.get(0),
        )?)
    }
    pub fn sync_income(&self, issuer: PeerId, income: u64) -> Result<()> {
        ensure!(income <= 1_000_000_000_000_000, "invalid credit total");
        let key = issuer.to_string();
        let previous: u64 = self
            .db
            .query_row(
                "SELECT amount FROM wallet_income WHERE issuer=?",
                [&key],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        if income != previous {
            self.db.execute(
                "INSERT OR REPLACE INTO wallet_income VALUES(?,?)",
                params![key, income],
            )?;
        }
        Ok(())
    }
    pub fn previous_seller(
        &self,
        issuer: PeerId,
        stream: &str,
        seq: u64,
    ) -> Result<Option<PeerId>> {
        let seller: Option<String> = self
            .db
            .query_row(
                "SELECT seller FROM wallet_debits WHERE issuer=? AND stream=? AND seq=?",
                params![issuer.to_string(), stream, seq],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(seller.map(|id| id.parse()).transpose()?)
    }
    pub fn spent(&self, issuer: PeerId, r: &Receipt) -> Result<()> {
        ensure!(!r.lan, "LAN transfers are free");
        self.db.execute(
            "INSERT OR IGNORE INTO wallet_debits(issuer,stream,seq,bytes,seller) VALUES(?,?,?,?,?)",
            params![issuer.to_string(), r.stream, r.seq, r.bytes, r.seller],
        )?;
        Ok(())
    }

    // The starter pool only decreases. Subsequent earnings at one issuer
    // cannot turn past spending into fresh credit at another issuer.
    pub fn wallet(&self, initial: u64, issuer: Option<PeerId>) -> Result<u64> {
        let target = issuer.map(|p| p.to_string());
        let mut stmt = self.db.prepare_cached(
            "WITH issuers AS (SELECT issuer FROM wallet_income UNION SELECT issuer FROM debit_totals)
             SELECT issuer, coalesce(starter,0),
               coalesce(i.amount,0) - (coalesce(d.amount,0) - coalesce(starter,0))
             FROM issuers LEFT JOIN wallet_income i USING(issuer)
             LEFT JOIN debit_totals d USING(issuer)",
        )?;
        let mut rows = stmt.query([])?;
        let mut earned = 0u64;
        let mut available = initial;
        while let Some(row) = rows.next()? {
            available = available.saturating_sub(row.get(1)?);
            let net: i64 = row.get(2)?;
            if net < 0 {
                available = available.saturating_sub(net.unsigned_abs());
            } else if target.is_none() || target.as_ref() == Some(&row.get::<_, String>(0)?) {
                earned = earned.saturating_add(net as u64);
            }
        }
        Ok(available.saturating_add(earned))
    }
    pub fn remember(&self, address: &str) -> Result<()> {
        self.db.execute(
            "INSERT OR IGNORE INTO seeds SELECT ? WHERE (SELECT count(*) FROM seeds)<64",
            [address],
        )?;
        Ok(())
    }
    pub fn seeds(&self) -> Result<Vec<String>> {
        let mut stmt = self.db.prepare("SELECT address FROM seeds LIMIT 64")?;
        Ok(stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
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
            let transferable: u64 = tx
                .query_row(
                    "SELECT amount FROM transferable WHERE peer=?",
                    [&sender],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or_default();
            ensure!(
                transferable >= delta,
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
    fn one_starter_balance_survives_restarts_and_is_not_per_publisher() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let a = PeerId::random();
        let b = PeerId::random();
        let db = Store::open(dir.path())?;
        let mut r = Receipt {
            lan: false,
            via: None,
            stream: "feed".into(),
            seq: 1,
            digest: "hash".into(),
            bytes: 300_000_000,
            seller: a.to_string(),
            recipient: [0; 32],
            expires: 0,
        };
        let initial = 1_000_000_000;
        assert_eq!(db.wallet(initial, None)?, initial);
        db.spent(a, &r)?;
        db.spent(a, &r)?;
        db.spent(b, &r)?;
        drop(db);
        let db = Store::open(dir.path())?;
        assert_eq!(db.wallet(initial, None)?, 400_000_000);
        db.sync_income(a, 500_000_000)?;
        assert_eq!(db.wallet(initial, Some(b))?, 400_000_000);
        assert_eq!(db.wallet(initial, Some(a))?, 900_000_000);
        assert_eq!(db.previous_seller(a, &r.stream, r.seq)?, Some(a));
        r.seq += 1;
        db.spent(a, &r)?;
        drop(db);
        let db = Store::open(dir.path())?;
        assert_eq!(db.wallet(initial, Some(b))?, 400_000_000);
        assert_eq!(db.wallet(initial, Some(a))?, 600_000_000);
        r.lan = true;
        assert!(db.spent(a, &r).is_err());
        Ok(())
    }
    #[test]
    fn migrate_before_funding_split() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let issuer = PeerId::random();
        let db = Connection::open(dir.path().join("node.sqlite"))?;
        db.execute_batch("
            CREATE TABLE wallet_debits (issuer TEXT,stream TEXT,seq INTEGER,bytes INTEGER NOT NULL,PRIMARY KEY(issuer,stream,seq));
            CREATE TABLE debit_totals (issuer TEXT PRIMARY KEY, amount INTEGER NOT NULL);
            CREATE TABLE wallet_income (issuer TEXT PRIMARY KEY,amount INTEGER NOT NULL);
            CREATE TRIGGER debit_update AFTER INSERT ON wallet_debits BEGIN
                INSERT INTO debit_totals VALUES(NEW.issuer,NEW.bytes);
            END;")?;
        db.execute(
            "INSERT INTO wallet_debits VALUES(?,'stream',1,90)",
            [issuer.to_string()],
        )?;
        db.execute(
            "INSERT INTO wallet_income VALUES(?,30)",
            [issuer.to_string()],
        )?;
        drop(db);
        let db = Store::open(dir.path())?;
        assert_eq!(db.wallet(100, None)?, 40);
        assert_eq!(db.previous_seller(issuer, "stream", 1)?, None);
        db.sync_income(issuer, 70)?;
        drop(db);
        let db = Store::open(dir.path())?;
        assert_eq!(db.wallet(100, Some(issuer))?, 80);
        assert_eq!(db.wallet(100, Some(PeerId::random()))?, 40);
        Ok(())
    }

    #[test]
    fn conserved_and_idempotent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = Store::open(dir.path())?;
        let buyer = PeerId::random();
        let seller = PeerId::random().to_string();
        let mut r = Receipt {
            lan: false,
            via: None,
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
        assert_eq!(db.income(&seller)?, 70);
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
        // New earnings spent on media are no longer allocatable, even when
        // the sender still has an unused starter allowance.
        let other = PeerId::random();
        r.seller = relay.to_string();
        r.bytes = 40;
        db.settle(other, &r, 100)?;
        r.seller = other.to_string();
        r.bytes = 30;
        assert_eq!(db.settle(relay, &r, 100)?, 110);
        assert_eq!(db.settle(relay, &r, 100)?, 110);
        assert!(db.allocate(relay, headset, 81, 100).is_err());
        assert_eq!(db.allocate(relay, headset, 80, 100)?, 100);
        db.record(20, 5, 25)?;
        assert!(db.record(0, 1, 25).is_err());
        Ok(())
    }
}
