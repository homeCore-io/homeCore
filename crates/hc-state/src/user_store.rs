//! redb-backed user account store.

use anyhow::Result;
use hc_auth::user::User;
use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};
use std::sync::Arc;
use uuid::Uuid;

const USERS_BY_ID: TableDefinition<&str, &str> = TableDefinition::new("users_by_id");
const USERS_BY_NAME: TableDefinition<&str, &str> = TableDefinition::new("users_by_name");

pub struct UserStore {
    db: Arc<Database>,
}

impl UserStore {
    pub fn new(db: Arc<Database>) -> Result<Self> {
        let write_txn = db.begin_write()?;
        {
            write_txn.open_table(USERS_BY_ID)?;
            write_txn.open_table(USERS_BY_NAME)?;
        }
        write_txn.commit()?;
        Ok(Self { db })
    }

    pub fn create_user(&self, user: &User) -> Result<()> {
        let json = serde_json::to_string(user)?;
        let id_str = user.id.to_string();
        let write_txn = self.db.begin_write()?;
        {
            let mut id_table = write_txn.open_table(USERS_BY_ID)?;
            id_table.insert(id_str.as_str(), json.as_str())?;
            let mut name_table = write_txn.open_table(USERS_BY_NAME)?;
            name_table.insert(user.username.as_str(), id_str.as_str())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub fn get_user_by_id(&self, id: Uuid) -> Result<Option<User>> {
        let id_str = id.to_string();
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(USERS_BY_ID)?;
        match table.get(id_str.as_str())? {
            Some(v) => Ok(Some(serde_json::from_str(v.value())?)),
            None => Ok(None),
        }
    }

    pub fn get_user_by_username(&self, username: &str) -> Result<Option<User>> {
        let read_txn = self.db.begin_read()?;
        let name_table = read_txn.open_table(USERS_BY_NAME)?;
        let Some(id_entry) = name_table.get(username)? else {
            return Ok(None);
        };
        let id_str = id_entry.value().to_string();
        drop(id_entry);
        drop(name_table);
        let id_table = read_txn.open_table(USERS_BY_ID)?;
        match id_table.get(id_str.as_str())? {
            Some(v) => Ok(Some(serde_json::from_str(v.value())?)),
            None => Ok(None),
        }
    }

    pub fn update_user(&self, user: &User) -> Result<()> {
        // Update only the id→json entry (username is immutable for now).
        let json = serde_json::to_string(user)?;
        let id_str = user.id.to_string();
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(USERS_BY_ID)?;
            table.insert(id_str.as_str(), json.as_str())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Change one user's record as it is now: read, changed by `change` and
    /// written back in one write transaction, which redb runs one at a time.
    /// Returns the record as written, or `None` if there is no such user
    /// (nothing is written then).
    ///
    /// For a change of some fields only. Reading a user, working for a
    /// while and writing the whole record back with [`Self::update_user`]
    /// writes back every other field as it was when read: a role or password
    /// an admin changed meanwhile was undone, with nothing said.
    pub fn update_user_with(
        &self,
        id: Uuid,
        change: impl FnOnce(&mut User),
    ) -> Result<Option<User>> {
        let id_str = id.to_string();
        let write_txn = self.db.begin_write()?;
        let user = {
            let mut table = write_txn.open_table(USERS_BY_ID)?;
            let current: Option<User> = match table.get(id_str.as_str())? {
                Some(v) => Some(serde_json::from_str(v.value())?),
                None => None,
            };
            match current {
                Some(mut user) => {
                    change(&mut user);
                    // Its id and name are what the tables are keyed by.
                    anyhow::ensure!(
                        user.id == id,
                        "a change to user {id} may not give it another id"
                    );
                    let json = serde_json::to_string(&user)?;
                    table.insert(id_str.as_str(), json.as_str())?;
                    Some(user)
                }
                None => None,
            }
        };
        write_txn.commit()?;
        Ok(user)
    }

    pub fn delete_user(&self, id: Uuid) -> Result<bool> {
        let id_str = id.to_string();
        let read_txn = self.db.begin_read()?;
        let id_table = read_txn.open_table(USERS_BY_ID)?;
        let Some(v) = id_table.get(id_str.as_str())? else {
            return Ok(false);
        };
        let user: User = serde_json::from_str(v.value())?;
        let username = user.username.clone();
        drop(v);
        drop(id_table);
        drop(read_txn);

        let write_txn = self.db.begin_write()?;
        {
            let mut id_table = write_txn.open_table(USERS_BY_ID)?;
            id_table.remove(id_str.as_str())?;
            let mut name_table = write_txn.open_table(USERS_BY_NAME)?;
            name_table.remove(username.as_str())?;
        }
        write_txn.commit()?;
        Ok(true)
    }

    pub fn list_users(&self) -> Result<Vec<User>> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(USERS_BY_ID)?;
        let mut out = Vec::new();
        let mut bad = Vec::new();
        for entry in table.iter()? {
            let (k, v) = entry?;
            match serde_json::from_str(v.value()) {
                Ok(user) => out.push(user),
                Err(_) => bad.push(k.value().to_string()),
            }
        }
        crate::warn_unreadable("user", &bad);
        Ok(out)
    }

    pub fn user_count(&self) -> Result<usize> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(USERS_BY_ID)?;
        Ok(table.len()? as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A corrupt user record is left out of the listing rather than failing it.
    #[test]
    fn a_corrupt_user_record_is_skipped_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(redb::Database::create(dir.path().join("u.redb")).unwrap());
        let store = UserStore::new(Arc::clone(&db)).unwrap();
        let w = db.begin_write().unwrap();
        w.open_table(USERS_BY_ID)
            .unwrap()
            .insert("broken", "{not json")
            .unwrap();
        w.commit().unwrap();

        assert!(store.list_users().unwrap().is_empty());
    }

    /// A user read, held for a while and written back whole undid whatever
    /// had been changed in between. A change made on the record as it is
    /// keeps the other one's.
    #[test]
    fn a_change_to_one_field_keeps_one_made_meanwhile_to_another() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(redb::Database::create(dir.path().join("u.redb")).unwrap());
        let store = UserStore::new(db).unwrap();
        let user = User {
            id: Uuid::new_v4(),
            username: "ada".into(),
            password_hash: "old".into(),
            role: hc_auth::Role::Admin,
            created_at: chrono::Utc::now(),
            token_version: 0,
            pin_hash: None,
        };
        store.create_user(&user).unwrap();

        // Read for a PIN change that takes a while...
        let read_early = store.get_user_by_id(user.id).unwrap().unwrap();
        // ...during which an admin takes the role away and ends the sessions.
        store
            .update_user_with(user.id, |u| {
                u.role = hc_auth::Role::ReadOnly;
                u.token_version += 1;
            })
            .unwrap()
            .unwrap();
        // The PIN is then set on the record as it is, not as it was read.
        assert_eq!(read_early.role, hc_auth::Role::Admin);
        let written = store
            .update_user_with(user.id, |u| u.pin_hash = Some("pin".into()))
            .unwrap()
            .unwrap();
        assert_eq!(written.role, hc_auth::Role::ReadOnly);
        assert_eq!(written.token_version, 1);
        assert_eq!(written.pin_hash.as_deref(), Some("pin"));
        let kept = store.get_user_by_id(user.id).unwrap().unwrap();
        assert_eq!(kept.role, hc_auth::Role::ReadOnly);
        assert_eq!(kept.token_version, 1);
        assert_eq!(kept.pin_hash.as_deref(), Some("pin"));

        // No such user: nothing is written, and it says so.
        let nobody = Uuid::new_v4();
        assert!(store
            .update_user_with(nobody, |u| u.token_version = 9)
            .unwrap()
            .is_none());
        assert!(store.get_user_by_id(nobody).unwrap().is_none());
    }
}
