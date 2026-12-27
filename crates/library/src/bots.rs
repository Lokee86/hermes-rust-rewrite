//! Bot Mode (plugins/mercury-bots): one bot = one profile with a persistent
//! identity and ONE canonical forever-chat, identified by NAME. The chat's
//! identity is (bot, session titled exactly "Bot Chat"); there is no stored
//! session-id pointer and recency never picks it. Bot chats are hidden from
//! the Sessions list, so the bot row is the only door.
use super::*;
use std::collections::BTreeMap;

pub const BOT_CHAT_TITLE: &str = "Bot Chat";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Bot {
    /// Profile name: lowercase letters, digits, `-` and `_`.
    pub name: String,
    pub display_name: String,
    #[serde(default)]
    pub emoji: String,
    #[serde(default)]
    pub description: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegisteredBot {
    pub id: String,
    pub bot: Bot,
}

/// The authoritative scope that originally owned a canonical roster transcript.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RosterAudience {
    Bot { registration_id: String, profile_name: String },
    Group { group_id: String },
}

pub struct BotDeletion {
    pub retained_profile: Option<PathBuf>,
}

#[derive(Default, Serialize, Deserialize)]
struct Roster {
    #[serde(default)] bots: Vec<Bot>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    profile_owners: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    profile_deletions: BTreeMap<String, String>,
}

impl Roster {
    fn registration(&self, bot: &Bot) -> String {
        self.profile_owners.get(&bot.name).cloned().unwrap_or_else(|| {
            format!("legacy:{}:{}", bot.name, bot.created_at)
        })
    }

    fn bot_by_registration(&self, id: &str) -> Option<&Bot> {
        self.bots.iter().find(|bot| !self.profile_deletions.contains_key(&bot.name) && self.registration(bot) == id)
    }
}

#[derive(Serialize, Deserialize)]
struct ProfileOwner {
    name: String,
    id: String,
}

const PROFILE_OWNER: &str = ".mercury-bot-owner.json";
const LEGACY_OWNER: &str = ".hermes-bot-owner.json";

// Called under the roster lock, after validating the directory. A stale or
// conflicting marker must never authorize adoption or recursive deletion.
fn owner_marker(profile: &Path, name: &str, expected: Option<&str>) -> Result<PathBuf> {
    let marker = profile.join(PROFILE_OWNER);
    let legacy = profile.join(LEGACY_OWNER);
    let metadata = match fs::symlink_metadata(&legacy) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(marker),
        Err(error) => return Err(error.into()),
    };
    ensure!(metadata.is_file(), "Legacy bot ownership marker must be a regular file");
    ensure!(matches!(fs::symlink_metadata(&marker), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
        "Conflicting bot ownership markers; its files were retained");
    let owner: ProfileOwner = serde_json::from_reader(File::open(&legacy)?)?;
    ensure!(owner.name == name && Some(owner.id.as_str()) == expected,
        "Bot profile ownership changed; its files were retained");
    fs::rename(legacy, &marker)?;
    Ok(marker)
}

fn retry_profile_operation<T>(mut operation: impl FnMut() -> Result<T>) -> Result<T> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(if cfg!(windows) { 20 } else { 0 });
    loop {
        match operation() {
            Ok(value) => return Ok(value),
            Err(_) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(250)),
            Err(error) => return Err(error),
        }
    }
}

fn remove_owned_profile(profile: &Path, name: &str, expected: &str) -> Result<()> {
    retry_profile_operation(|| remove_owned_profile_once(profile, name, expected))
}

fn remove_owned_profile_once(profile: &Path, name: &str, expected: &str) -> Result<()> {
    let metadata = match fs::symlink_metadata(profile) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    ensure!(metadata.file_type().is_dir(), "Bot deletion directory must be a regular directory");
    let marker = owner_marker(profile, name, Some(expected))?;
    match fs::symlink_metadata(&marker) {
        Ok(metadata) => {
            ensure!(metadata.file_type().is_file(), "Bot ownership marker must be a regular file");
            let owner: ProfileOwner = serde_json::from_reader(File::open(&marker)?)?;
            ensure!(owner.name == name && owner.id == expected, "Bot profile ownership changed; its files were retained");
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A previous attempt may have removed the marker immediately before
            // the final directory removal. Only an empty directory is safe here.
            fs::remove_dir(profile).context("Bot profile ownership is unavailable; its files were retained")?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    }
    for entry in fs::read_dir(profile)? {
        let entry = entry?;
        if entry.file_name() == PROFILE_OWNER { continue; }
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    fs::remove_file(marker)?;
    fs::remove_dir(profile)?;
    Ok(())
}

/// "Research Helper" → "research-helper".
fn profile_name(display: &str) -> String {
    let mut out = String::new();
    for c in display.trim().chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() { out.push(c); } else if !out.ends_with('-') && !out.is_empty() { out.push('-'); }
    }
    out.trim_end_matches('-').chars().take(48).collect()
}

/// The SOUL a bot is born with (soul.ts), written to its profile's SOUL.md.
fn soul(bot: &Bot, instructions: &str) -> String {
    let mut text = format!("# {}\n\nYou are {}, a named Mercury agent.", bot.display_name, bot.display_name);
    if !bot.description.trim().is_empty() { text.push_str(&format!(" {}", bot.description.trim())); }
    if !instructions.trim().is_empty() { text.push_str(&format!("\n\n## How you work\n\n{}", instructions.trim())); }
    text.push('\n');
    text
}

impl Library {
    fn roster_path(&self) -> PathBuf { self.root.join("bots.json") }
    fn lock_roster(&self) -> Result<File> {
        let path = self.root.join(".bots.lock");
        if let Ok(metadata) = fs::symlink_metadata(&path) {
            ensure!(metadata.file_type().is_file(), "Bot roster lock must be a regular file");
        }
        let lock = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
        lock.lock_exclusive()?;
        Ok(lock)
    }
    fn read_roster(&self) -> Result<Roster> {
        match fs::read(self.roster_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("Could not read the bot roster"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Roster::default()),
            Err(e) => Err(e.into()),
        }
    }
    fn checked_bot_profile(&self, roster: &Roster, name: &str) -> Result<Option<(PathBuf, bool)>> {
        ensure!(roster.bots.iter().any(|bot| bot.name == name), "This bot no longer exists");
        let profile = self.bot_profile(name)?;
        self.ensure_profiles_dir()?;
        let metadata = match fs::symlink_metadata(&profile) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(metadata.file_type().is_dir(), "Bot profile must be a regular directory");
        ensure!(fs::canonicalize(&profile)? == profile, "Bot profile path does not match its library-owned location");
        let marker = owner_marker(&profile, name, roster.profile_owners.get(name).map(String::as_str))?;
        let owned = match (roster.profile_owners.get(name), fs::symlink_metadata(&marker)) {
            (Some(expected), Ok(metadata)) if metadata.file_type().is_file() => {
                let owner: ProfileOwner = serde_json::from_reader(File::open(marker)?)?;
                ensure!(owner.name == name && &owner.id == expected, "Bot profile ownership changed; its files were retained");
                true
            }
            // An old roster cannot prove that its directory was created for the bot.
            (None, Err(error)) if error.kind() == std::io::ErrorKind::NotFound => false,
            _ => bail!("Bot profile ownership is unavailable; its files were retained"),
        };
        Ok(Some((profile, owned)))
    }
    /// The bot's own profile folder: SOUL.md, settings, memory and skills.
    pub fn bot_profile(&self, name: &str) -> Result<PathBuf> {
        ensure!(profiles::valid_name(name), "Invalid bot name");
        Ok(self.root.join("profiles").join(name))
    }
    /// Open a bot home for a session. Older bots can predate profile IDs.
    /// The ID binds writes to a home. Only a matching ownership marker permits deletion.
    pub fn bot_session_profile(&self, name: &str) -> Result<PathBuf> {
        let _profiles = self.lock_profiles()?;
        let _bots = self.lock_roster()?;
        let roster = self.read_roster()?;
        ensure!(!roster.profile_deletions.contains_key(name), "Retry deleting this bot before opening it");
        let (home, _) = self.checked_bot_profile(&roster, name)?
            .context("The bot profile is unavailable")?;
        Self::refuse_incomplete_deletion(&home)?;
        profiles::named_home_identity(&home)?;
        Ok(home)
    }

    /// Verify a bot profile is an exact canonical direct child of this library.
    /// Destructive cleanup separately requires its saved ownership marker.
    /// `None` is allowed after a prior directory-removal attempt, while the
    /// roster still provides the bot's ownership record for retrying cleanup.
    pub fn canonical_bot_profile(&self, name: &str) -> Result<Option<PathBuf>> {
        let expected = self.bot_profile(name)?;
        let metadata = match fs::symlink_metadata(&expected) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(metadata.file_type().is_dir(), "Bot profile path is not a directory");
        let canonical = fs::canonicalize(&expected).context("Could not verify bot profile ownership")?;
        ensure!(canonical == expected, "Bot profile path does not match its library-owned location");
        Ok(Some(canonical))
    }
    pub fn bots(&self) -> Result<Vec<Bot>> { Ok(self.read_roster()?.bots) }

    /// Registrations survive display-name edits and are never reused after deletion.
    pub fn registered_bots(&self) -> Result<Vec<RegisteredBot>> {
        let roster = self.read_roster()?;
        Ok(roster.bots.iter().filter(|bot| !roster.profile_deletions.contains_key(&bot.name)).map(|bot| RegisteredBot {
            id: roster.registration(bot),
            bot: bot.clone(),
        }).collect())
    }

    pub fn bot_registration(&self, name: &str) -> Result<String> {
        let roster = self.read_roster()?;
        let bot = roster.bots.iter().find(|bot| bot.name == name && !roster.profile_deletions.contains_key(name))
            .context("This bot no longer exists")?;
        Ok(roster.registration(bot))
    }

    /// Resolve the host-owned roster audience by its actual conversation ID.
    /// A detached transcript retains its original value for source cleanup.
    /// Existing active chats created before this metadata was recorded resolve
    /// through the same current roster and receive a durable binding on open.
    pub fn roster_audience(&self, session_id: &str) -> Result<Option<RosterAudience>> {
        let session = self.session(session_id)?;
        if session.bot.is_none() {
            return Ok(session.roster_audience);
        }
        self.active_roster_audience(&session)
    }

    /// The current verified audience of a transcript that is still roster-owned.
    pub fn active_roster_audience(&self, session: &SessionSummary) -> Result<Option<RosterAudience>> {
        let Some(owner) = session.bot.as_deref() else { return Ok(None) };
        let resolved = if let Some(id) = owner.strip_prefix("group:") {
            ensure!(self.groups()?.iter().any(|group| group.id == id), "This group no longer exists");
            RosterAudience::Group { group_id: id.to_owned() }
        } else {
            RosterAudience::Bot { registration_id: self.bot_registration(owner)?, profile_name: owner.to_owned() }
        };
        ensure!(session.roster_audience.as_ref().is_none_or(|stored| stored == &resolved), "The roster registration changed");
        Ok(Some(resolved))
    }

    pub fn create_bot(&self, display_name: &str, description: &str, instructions: &str, emoji: &str) -> Result<Bot> {
        let display_name = display_name.trim();
        ensure!(!display_name.is_empty(), "Give the bot a name");
        ensure!(display_name.chars().count() <= 60, "A bot name must contain at most 60 characters");
        let name = profile_name(display_name);
        ensure!(!name.is_empty() && safe_id(&name), "Use letters or digits in the bot's name");
        ensure!(name != "default", "\"default\" is reserved for your main profile");
        let _profiles_lock = self.lock_profiles()?;
        let _roster_lock = self.lock_roster()?;
        let mut roster = self.read_roster()?;
        ensure!(!roster.bots.iter().any(|bot| bot.name == name), "A bot named {display_name} already exists");
        let bot = Bot { name: name.clone(), display_name: display_name.into(), emoji: emoji.trim().chars().take(4).collect(), description: description.trim().into(), created_at: now() };
        let profile = self.bot_profile(&name)?;
        self.ensure_profiles_dir()?;
        fs::create_dir(&profile).context("A profile with that name already exists")?;
        let owner = new_id("bot-owner");
        let initialized = (|| -> Result<()> {
            atomic_json(&profile.join(PROFILE_OWNER), &ProfileOwner { name: name.clone(), id: owner.clone() })?;
            mercury_engine::profile_home::write_identity(&profile)?;
            fs::write(profile.join("SOUL.md"), soul(&bot, instructions))?;
            // A bot starts from the main profile's settings, then owns its own copy.
            let main_settings = self.root.join("agent-settings.json");
            if main_settings.is_file() { fs::copy(main_settings, profile.join("agent-settings.json"))?; }
            Ok(())
        })();
        if let Err(error) = initialized {
            // Remove only files initialized here; unrelated files are retained.
            for file in [PROFILE_OWNER, mercury_engine::profile_home::IDENTITY_FILE, "SOUL.md", "agent-settings.json"] {
                let _ = fs::remove_file(profile.join(file));
            }
            let _ = fs::remove_dir(&profile);
            return Err(error);
        }
        roster.bots.push(bot.clone());
        roster.profile_owners.insert(name.clone(), owner);
        atomic_json(&self.roster_path(), &roster)?;
        Ok(bot)
    }

    pub fn update_bot(&self, name: &str, display_name: &str, description: &str, emoji: &str) -> Result<Bot> {
        self.change_bot(name, display_name, description, emoji, None)
    }

    /// Load the bot editor from disk under the same locks as its save.
    pub fn bot_edit_snapshot(&self, name: &str) -> Result<(RegisteredBot, String)> {
        let _profiles = self.lock_profiles()?;
        let _lock = self.lock_roster()?;
        let roster = self.read_roster()?;
        ensure!(!roster.profile_deletions.contains_key(name), "Retry deleting this bot before changing it");
        let (profile, _) = self.checked_bot_profile(&roster, name)?.context("The bot profile is unavailable")?;
        let bot = roster.bots.iter().find(|bot| bot.name == name).context("This bot no longer exists")?;
        let original = RegisteredBot { id: roster.registration(bot), bot: bot.clone() };
        Ok((original, profiles::soul::read_soul(&profile)?))
    }

    pub fn save_bot_edit(
        &self, original: &RegisteredBot, saved: &str, display_name: &str,
        description: &str, emoji: &str, text: &str,
    ) -> Result<Bot> {
        self.change_bot(&original.bot.name, display_name, description, emoji, Some((original, saved, text)))
    }

    fn change_bot(
        &self, name: &str, display_name: &str, description: &str, emoji: &str,
        edit: Option<(&RegisteredBot, &str, &str)>,
    ) -> Result<Bot> {
        let _profiles = self.lock_profiles()?;
        let _lock = self.lock_roster()?;
        let mut roster = self.read_roster()?;
        ensure!(!roster.profile_deletions.contains_key(name), "Retry deleting this bot before changing it");
        let change = if let Some((original, saved, text)) = edit {
            ensure!(roster.bot_by_registration(&original.id) == Some(&original.bot), "{}", profiles::soul::EDIT_CONFLICT);
            let (profile, _) = self.checked_bot_profile(&roster, name)?
                .context("The bot profile is unavailable")?;
            profiles::soul::check_soul(&profile, saved)?;
            (saved != text).then_some((profile, text))
        } else {
            None
        };
        let index = roster.bots.iter().position(|bot| bot.name == name).context("This bot no longer exists")?;
        ensure!(!display_name.trim().is_empty(), "Give the bot a name");
        let bot = &mut roster.bots[index];
        let previous = bot.clone();
        bot.display_name = display_name.trim().into(); bot.description = description.trim().into(); bot.emoji = emoji.trim().chars().take(4).collect();
        let updated = bot.clone();
        if previous != updated {
            atomic_json(&self.roster_path(), &roster)?;
        }
        if let Some((profile, text)) = change && let Err(error) = profiles::soul::write_soul(&profile, text) {
            if previous != updated {
                roster.bots[index] = previous;
                atomic_json(&self.roster_path(), &roster).context("Could not restore bot details after saving the instructions failed")?;
            }
            return Err(error);
        }
        Ok(updated)
    }

    pub fn bot_soul(&self, name: &str) -> Result<String> {
        profiles::soul::read_soul(&self.bot_profile(name)?)
    }
    pub fn set_bot_soul(&self, name: &str, text: &str) -> Result<()> {
        let _profiles_lock = self.lock_profiles()?;
        let _roster_lock = self.lock_roster()?;
        let roster = self.read_roster()?;
        ensure!(!roster.profile_deletions.contains_key(name), "Retry deleting this bot before changing it");
        let (profile, _) = self.checked_bot_profile(&roster, name)?
            .context("The bot profile is unavailable")?;
        profiles::soul::write_soul(&profile, text)
    }

    /// Removes the bot and its owned profile. Legacy directories are retained.
    pub fn delete_bot(&self, name: &str) -> Result<()> {
        self.delete_bot_with_outcome(name).map(|_| ())
    }

    /// Reports an unverified legacy profile retained after removing the roster entry.
    pub fn delete_bot_with_outcome(&self, name: &str) -> Result<BotDeletion> {
        self.delete_bot_with_cleanup(name, |_| Ok(()))
    }

    /// Run host cleanup only for a verified owned profile, before removing it.
    /// The caller must stop profile services and hold their lifecycle fences.
    pub fn delete_bot_with_cleanup(
        &self,
        name: &str,
        cleanup: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<BotDeletion> {
        let _profiles_lock = self.lock_profiles()?;
        let _roster_lock = self.lock_roster()?;
        let mut roster = self.read_roster()?;
        ensure!(roster.bots.iter().any(|bot| bot.name == name), "This bot no longer exists");
        let profile = if let Some(owner) = roster.profile_deletions.get(name) {
            ensure!(roster.profile_owners.get(name) == Some(owner), "Invalid bot profile deletion record");
            Some((self.bot_profile(name)?, true))
        } else {
            self.checked_bot_profile(&roster, name)?
        };
        let retained_profile = match profile {
            Some((profile, true)) => {
                let owner = roster.profile_owners.get(name).context("Missing bot profile owner")?.clone();
                ensure!(safe_id(&owner), "Invalid bot profile owner");
                let staging = self.ensure_profiles_dir()?.join(format!(".deleting-bot-{name}-{owner}"));
                if !roster.profile_deletions.contains_key(name) {
                    cleanup(&profile)?;
                    roster.profile_deletions.insert(name.to_owned(), owner.clone());
                    atomic_json(&self.roster_path(), &roster)?;
                }
                if !staging.try_exists()? && fs::symlink_metadata(&profile).is_ok() {
                    retry_profile_operation(|| {
                        self.checked_bot_profile(&roster, name)?.context("The bot profile is unavailable")?;
                        fs::rename(&profile, &staging).context("Could not prepare bot profile removal; retry deleting the bot")
                    })?;
                }
                remove_owned_profile(&staging, name, &owner)
                    .context("Could not remove bot profile; retry deleting the bot")?;
                #[cfg(unix)]
                File::open(self.ensure_profiles_dir()?)?.sync_all()?;
                None
            }
            Some((profile, false)) => Some(profile),
            None => None,
        };
        let removed = roster.bots.iter().find(|bot| bot.name == name).context("This bot no longer exists")?;
        let audience = RosterAudience::Bot {
            registration_id: roster.registration(removed),
            profile_name: name.to_owned(),
        };
        self.with_catalog(true, |catalog| {
            for record in catalog.sessions.iter_mut().filter(|r| r.bot.as_deref() == Some(name)) {
                record.archived = true;
                record.bot = None;
                record.member_readable = Some(false);
                record.roster_audience.get_or_insert_with(|| audience.clone());
                record.title = format!("{} (deleted bot)", record.title);
            }
            Ok(())
        })?;
        let before = roster.bots.len();
        roster.bots.retain(|bot| bot.name != name);
        roster.profile_owners.remove(name);
        roster.profile_deletions.remove(name);
        ensure!(roster.bots.len() < before, "This bot no longer exists");
        atomic_json(&self.roster_path(), &roster)?;
        // A group keeps working without the bot: admission refuses a turn naming a missing member.
        let _groups = self.lock_groups()?;
        let mut groups = self.groups()?;
        let mut changed = false;
        for group in &mut groups {
            let count = group.members.len();
            group.members.retain(|member| member != name);
            changed |= group.members.len() != count;
        }
        if changed {
            atomic_json(&self.groups_path(), &Groups { groups })?;
        }
        Ok(BotDeletion { retained_profile })
    }

    /// Resolve the registry every time, including the existing private Desktop flow.
    pub fn bot_chat(&self, name: &str) -> Result<SessionSummary> {
        let _lock = self.lock_roster()?;
        let roster = self.read_roster()?;
        let bot = roster.bots.iter().find(|bot| bot.name == name).context("This bot no longer exists")?;
        ensure!(!roster.profile_deletions.contains_key(name), "Retry deleting this bot before opening it");
        let audience = RosterAudience::Bot { registration_id: roster.registration(bot), profile_name: name.to_owned() };
        self.open_roster_chat(name, BOT_CHAT_TITLE, audience, true, true)
    }

    /// Open by the stable bot registration and leave the owner's local selection unchanged.
    pub fn registered_bot_chat(&self, registration: &str, allow_create: bool) -> Result<SessionSummary> {
        let _lock = self.lock_roster()?;
        let roster = self.read_roster()?;
        let bot = roster.bot_by_registration(registration).context("This bot no longer exists")?;
        let audience = RosterAudience::Bot { registration_id: registration.to_owned(), profile_name: bot.name.clone() };
        self.open_roster_chat(&bot.name, BOT_CHAT_TITLE, audience, allow_create, false)
    }

    fn open_roster_chat(&self, owner: &str, title: &str, audience: RosterAudience, allow_create: bool, local: bool) -> Result<SessionSummary> {
        self.with_catalog(true, |catalog| {
            if let Some(record) = catalog.sessions.iter_mut().find(|record| record.bot.as_deref() == Some(owner)) {
                ensure!(record.roster_audience.as_ref().is_none_or(|stored| stored == &audience), "The roster registration changed");
                record.roster_audience.get_or_insert(audience);
                if local && !owner.starts_with("group:") {
                    record.archived = false;
                }
                let summary = self.summary(record);
                if local {
                    catalog.active_session = Some(summary.id.clone());
                }
                return Ok(summary);
            }
            ensure!(allow_create, "No conversation exists for this roster entry");
            let mut record = self.new_record(None, Some(title), SessionSource::Native);
            record.bot = Some(owner.to_owned());
            record.roster_audience = Some(audience);
            let directory = self.create_directory(&record.id)?;
            if let Err(error) = mercury_engine::create_conversation(&directory, &History::default()) {
                let _ = fs::remove_dir(&directory);
                return Err(error);
            }
            if local {
                catalog.active_session = Some(record.id.clone());
            }
            let summary = self.summary(&record);
            catalog.sessions.push(record);
            Ok(summary)
        })
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bot_profile_ids_are_fresh_on_creation_and_name_reuse() {
        use mercury_engine::profile_home::{ProfileTarget, identity};
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let bot = library.create_bot("Worker", "", "", "").unwrap();
        let home = library.bot_profile(&bot.name).unwrap();
        let original = identity(&home).unwrap().unwrap();
        let runtime = mercury_engine::plugins::PluginRuntime::new(home.clone(), None);
        assert!(runtime.lock_for_write().is_ok());
        library.delete_bot(&bot.name).unwrap();
        assert!(runtime.lock_for_write().is_err());
        assert!(!home.exists());
        library.create_bot("Worker", "", "", "").unwrap();
        assert_ne!(identity(&home).unwrap().unwrap(), original);
        assert!(runtime.lock_for_write().is_err());
        assert!(!home.join("plugin-data").exists());
    }

    #[test]
    fn legacy_roster_without_a_marker_can_start_plugins_but_never_owns_the_directory() {
        use mercury_engine::profile_home::{ProfileTarget, identity};
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let home = library.bot_profile("worker").unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("important.txt"), "retained").unwrap();
        let bot = Bot { name: "worker".into(), display_name: "Worker".into(), emoji: String::new(), description: String::new(), created_at: now() };
        atomic_json(&library.roster_path(), &serde_json::json!({"bots":[bot]})).unwrap();
        let opened = library.bot_session_profile("worker").unwrap();
        let runtime = mercury_engine::plugins::PluginRuntime::new(opened, None);
        runtime.lock_for_write().unwrap();
        let id = identity(&home).unwrap().unwrap();
        library.bot_session_profile("worker").unwrap();
        assert_eq!(identity(&home).unwrap(), Some(id));
        assert!(!home.join(PROFILE_OWNER).exists());
        let outcome = library.delete_bot_with_cleanup("worker", |_| bail!("Unowned profile")).unwrap();
        assert_eq!(outcome.retained_profile, Some(home.clone()));
        assert_eq!(fs::read_to_string(home.join("important.txt")).unwrap(), "retained");
    }

    #[test]
    fn nested_bot_writes_refuse_a_renamed_or_replaced_parent_without_leaving_files() {
        use mercury_engine::profile_home::ProfileTarget;
        let dir = tempfile::tempdir().unwrap();
        let registry = Library::open(dir.path()).unwrap();
        let path = registry.create_profile("team").unwrap().path;
        let team = Library::open(&path).unwrap();
        team.create_bot("Worker", "", "", "").unwrap();
        let home = team.bot_session_profile("worker").unwrap();
        let runtime = mercury_engine::plugins::PluginRuntime::new(home.clone(), None);
        let worker = Library::open(&home).unwrap();
        let lock = fs::OpenOptions::new().read(true).write(true).open(registry.root().join("profiles.lock")).unwrap();
        for target in [runtime.as_ref() as &dyn ProfileTarget, &worker] {
            let _write = target.lock_for_write().unwrap();
            let busy = fs2::FileExt::try_lock_exclusive(&lock).unwrap_err();
            assert_eq!(busy.raw_os_error(), fs2::lock_contended_error().raw_os_error());
        }
        registry.rename_profile("team", "office").unwrap();
        assert!(runtime.lock_for_write().is_err());
        assert!(Library::open(&home).is_err());
        assert!(!path.exists());
        registry.create_profile("team").unwrap();
        assert!(runtime.lock_for_write().is_err());
        assert!(Library::open(&home).is_err());
        assert!(worker.lock_for_write().is_err());
        assert!(worker.set_profile_soul("default", "late", worker.identity()).is_err());
        assert!(!path.join("profiles.lock").exists());
        assert!(!home.exists());
        let replacement = Library::open(path).unwrap();
        replacement.create_bot("Worker", "", "", "").unwrap();
        assert!(team.update_bot("worker", "Stale", "", "").is_err());
        assert!(team.set_bot_soul("worker", "late").is_err());
        assert!(team.set_profile_soul("worker", "late", None).is_err());
        assert!(worker.profile_soul_snapshot("default").is_err());
        assert_eq!(replacement.bots().unwrap()[0].display_name, "Worker");
        assert_ne!(replacement.bot_soul("worker").unwrap(), "late");
        assert!(runtime.lock_for_write().is_err());
        assert!(worker.lock_for_write().is_err());
        assert!(!home.join("plugin-data").exists());
    }

    #[test]
    fn restoring_the_parent_archive_invalidates_old_bot_writers() {
        use mercury_engine::profile_home::{IDENTITY_FILE, ProfileTarget};
        let dir = tempfile::tempdir().unwrap();
        let registry = Library::open(dir.path()).unwrap();
        let team = Library::open(registry.create_profile("team").unwrap().path).unwrap();
        team.create_bot("Worker", "", "", "").unwrap();
        let home = team.bot_session_profile("worker").unwrap();
        let worker = Library::open(&home).unwrap();
        let runtime = mercury_engine::plugins::PluginRuntime::new(home.clone(), None);
        let profiles = team.root().join("profiles");
        fs::create_dir(profiles.join("legacy")).unwrap();
        fs::write(profiles.join("notes"), "keep").unwrap();
        let archive = dir.path().join("team.tar.gz");
        registry.export_profile("team", &archive).unwrap();
        registry.rename_profile("team", "office").unwrap();
        registry.import_profile(&archive).unwrap();
        assert!(runtime.lock_for_write().is_err());
        assert!(worker.lock_for_write().is_err());
        let restored = Library::open(team.root()).unwrap();
        assert!(!profiles.join("legacy").join(IDENTITY_FILE).exists());
        assert_eq!(fs::read_to_string(profiles.join("notes")).unwrap(), "keep");
        let fresh = Library::open(restored.bot_session_profile("worker").unwrap()).unwrap();
        assert_ne!(worker.identity(), fresh.identity());
        fresh.lock_for_write().unwrap();
        fresh.set_profile_soul("default", "restored", fresh.identity()).unwrap();
        assert_eq!(restored.bot_soul("worker").unwrap(), "restored");
    }

    #[test]
    fn restoring_the_parent_archive_invalidates_writers_of_a_bot_inside_a_bot() {
        use mercury_engine::profile_home::ProfileTarget;
        let dir = tempfile::tempdir().unwrap();
        let registry = Library::open(dir.path()).unwrap();
        let team = Library::open(registry.create_profile("team").unwrap().path).unwrap();
        team.create_bot("Worker", "", "", "").unwrap();
        let worker = Library::open(team.bot_session_profile("worker").unwrap()).unwrap();
        worker.create_bot("Helper", "", "", "").unwrap();
        let home = worker.bot_session_profile("helper").unwrap();
        let helper = Library::open(&home).unwrap();
        let runtime = mercury_engine::plugins::PluginRuntime::new(home.clone(), None);
        let archive = dir.path().join("team.tar.gz");
        registry.export_profile("team", &archive).unwrap();
        registry.rename_profile("team", "office").unwrap();
        registry.import_profile(&archive).unwrap();
        assert!(home.is_dir());
        assert!(runtime.lock_for_write().is_err());
        assert!(helper.lock_for_write().is_err());
        let reopened = Library::open(&home).unwrap();
        assert_ne!(helper.identity(), reopened.identity());
        reopened.lock_for_write().unwrap();
        mercury_engine::plugins::PluginRuntime::new(home, None).lock_for_write().unwrap();
    }

    #[test]
    fn interrupted_bot_deletion_refuses_writers_before_the_directory_moves() {
        use mercury_engine::profile_home::ProfileTarget;
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let bot = library.create_bot("Worker", "", "", "").unwrap();
        let home = library.bot_session_profile(&bot.name).unwrap();
        let worker = Library::open(&home).unwrap();
        let runtime = mercury_engine::plugins::PluginRuntime::new(home, None);
        let mut roster = library.read_roster().unwrap();
        roster.profile_deletions.insert(bot.name.clone(), roster.profile_owners[&bot.name].clone());
        atomic_json(&library.roster_path(), &roster).unwrap();
        assert!(runtime.lock_for_write().is_err());
        assert!(worker.lock_for_write().is_err());
        assert!(Library::open(worker.root()).is_err());
        assert!(library.set_profile_soul("worker", "late", worker.identity()).is_err());
        assert!(library.set_bot_soul("worker", "late").is_err());
        library.delete_bot("worker").unwrap();
    }

    #[test]
    fn opening_an_older_bot_checks_ownership_before_recording_its_first_profile_id() {
        use mercury_engine::profile_home::{IDENTITY_FILE, identity};
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let bot = library.create_bot("Worker", "", "", "").unwrap();
        let home = library.bot_profile(&bot.name).unwrap();
        let marker = home.join(PROFILE_OWNER);
        let owner = fs::read(&marker).unwrap();
        fs::remove_file(home.join(IDENTITY_FILE)).unwrap();
        fs::remove_file(&marker).unwrap();
        assert!(library.bot_session_profile(&bot.name).is_err());
        assert_eq!(identity(&home).unwrap(), None);
        fs::write(&marker, owner).unwrap();
        assert_eq!(library.bot_session_profile(&bot.name).unwrap(), home);
        let original = identity(&home).unwrap().unwrap();
        library.bot_session_profile(&bot.name).unwrap();
        assert_eq!(identity(&home).unwrap().unwrap(), original);

        let mut roster = library.read_roster().unwrap();
        roster.profile_deletions.insert(bot.name.clone(), roster.profile_owners[&bot.name].clone());
        atomic_json(&library.roster_path(), &roster).unwrap();
        fs::remove_file(home.join(IDENTITY_FILE)).unwrap();
        assert!(library.bot_session_profile(&bot.name).is_err());
        assert_eq!(identity(&home).unwrap(), None);
    }

    #[test]
    fn bot_creation_does_not_adopt_an_existing_profile() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let profile = library.create_profile("work").unwrap();
        fs::write(profile.path.join("SOUL.md"), "Existing profile instructions").unwrap();
        fs::write(profile.path.join("agent-settings.json"), "{\"max_turns\":7}").unwrap();
        fs::write(library.root().join("agent-settings.json"), "{\"max_turns\":9}").unwrap();

        assert!(library.create_bot("Work", "", "New bot instructions", "").is_err());
        assert!(library.bots().unwrap().is_empty());
        assert_eq!(fs::read_to_string(profile.path.join("SOUL.md")).unwrap(), "Existing profile instructions");
        assert_eq!(fs::read_to_string(profile.path.join("agent-settings.json")).unwrap(), "{\"max_turns\":7}");
    }

    #[test]
    fn concurrent_bot_and_profile_creation_reserve_one_directory() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let profile_library = library.clone();
        let profile_barrier = barrier.clone();
        let profile = std::thread::spawn(move || {
            profile_barrier.wait();
            profile_library.create_profile("shared").is_ok()
        });
        let bot = std::thread::spawn(move || {
            barrier.wait();
            library.create_bot("Shared", "", "", "").is_ok()
        });
        assert_ne!(profile.join().unwrap(), bot.join().unwrap());
    }

    #[test]
    fn deleting_a_legacy_bot_retains_the_preexisting_profile_and_archives_its_chat() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let profile = library.create_profile("work").unwrap();
        fs::write(profile.path.join("important.txt"), "Existing profile data").unwrap();
        fs::write(profile.path.join("SOUL.md"), "Legacy instructions").unwrap();
        let bot = Bot { name: "work".into(), display_name: "Work".into(), emoji: String::new(), description: String::new(), created_at: now() };
        // This is the old format, including the state left by a past collision.
        atomic_json(&library.roster_path(), &serde_json::json!({"bots":[bot]})).unwrap();
        let chat = library.bot_chat("work").unwrap();
        library.set_bot_soul("work", "Updated legacy instructions").unwrap();

        let outcome = library.delete_bot_with_cleanup("work", |_| bail!("Legacy profile cleanup must not run")).unwrap();
        assert_eq!(outcome.retained_profile.as_deref(), Some(profile.path.as_path()));
        assert!(library.bots().unwrap().is_empty());
        assert_eq!(fs::read_to_string(profile.path.join("important.txt")).unwrap(), "Existing profile data");
        assert_eq!(fs::read_to_string(profile.path.join("SOUL.md")).unwrap(), "Updated legacy instructions");
        let retained = library.profiles().unwrap().into_iter().find(|profile| profile.name == "work").unwrap();
        assert!(!retained.is_bot);
        let archived = library.session(&chat.id).unwrap();
        assert!(archived.archived);
        assert!(archived.bot.is_none());
    }

    #[test]
    fn deleting_a_replaced_owned_profile_retains_its_files_and_roster() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let bot = library.create_bot("Helper", "", "", "").unwrap();
        let profile = library.bot_profile(&bot.name).unwrap();
        fs::rename(&profile, dir.path().join("original-profile")).unwrap();
        fs::create_dir(&profile).unwrap();
        fs::write(profile.join("important.txt"), "Replacement profile data").unwrap();

        assert!(library.delete_bot(&bot.name).is_err());
        assert_eq!(fs::read_to_string(profile.join("important.txt")).unwrap(), "Replacement profile data");
        assert_eq!(library.bots().unwrap().len(), 1);
    }

    #[test]
    fn an_interrupted_owned_profile_deletion_remains_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let bot = library.create_bot("Helper", "", "", "").unwrap();
        let chat = library.bot_chat(&bot.name).unwrap();
        let profile = library.bot_profile(&bot.name).unwrap();
        let mut roster = library.read_roster().unwrap();
        let owner = roster.profile_owners[&bot.name].clone();
        roster.profile_deletions.insert(bot.name.clone(), owner.clone());
        atomic_json(&library.roster_path(), &roster).unwrap();
        let staging = profile.parent().unwrap().join(format!(".deleting-bot-{}-{owner}", bot.name));
        fs::rename(profile, &staging).unwrap();
        // A missing marker with remaining data cannot authorize deletion.
        fs::remove_file(staging.join(PROFILE_OWNER)).unwrap();
        assert!(library.delete_bot(&bot.name).is_err());
        assert_eq!(library.bots().unwrap().len(), 1);
        assert!(library.session(&chat.id).unwrap().bot.is_some());
        assert!(library.create_profile(&bot.name).is_err());
        atomic_json(&staging.join(PROFILE_OWNER), &ProfileOwner { name: bot.name.clone(), id: owner }).unwrap();

        let reopened = Library::open(library.root()).unwrap();
        assert!(reopened.delete_bot_with_outcome(&bot.name).unwrap().retained_profile.is_none());
        assert!(reopened.bots().unwrap().is_empty());
        assert!(!staging.exists());
        assert!(reopened.session(&chat.id).unwrap().archived);
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_profile_keeps_a_retryable_bot_deletion() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let bot = library.create_bot("Helper", "", "", "").unwrap();
        let profile = library.bot_profile(&bot.name).unwrap();
        let held = fs::OpenOptions::new().create_new(true).write(true).share_mode(0).open(profile.join("held.txt")).unwrap();
        assert!(library.delete_bot(&bot.name).is_err());
        assert_eq!(library.bots().unwrap().len(), 1);
        drop(held);
        assert!(library.delete_bot_with_outcome(&bot.name).unwrap().retained_profile.is_none());
        assert!(library.bots().unwrap().is_empty());
    }

    #[test]
    fn bot_owns_one_hidden_canonical_chat() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let bot = library.create_bot("Research Helper", "Finds papers.", "Cite sources.", "🔬").unwrap();
        assert_eq!(bot.name, "research-helper");
        assert!(library.bot_soul(&bot.name).unwrap().contains("Cite sources."));
        assert!(library.create_bot("research helper", "", "", "").is_err(), "names are unique");
        let chat = library.bot_chat(&bot.name).unwrap();
        assert_eq!(chat.title, BOT_CHAT_TITLE);
        // Same row every time, even after the user renames other chats or time passes.
        assert_eq!(library.bot_chat(&bot.name).unwrap().id, chat.id);
        // Hidden from the Sessions list, and never reused as a "New chat" draft.
        assert!(library.list_sessions(&SessionQuery::default()).unwrap().is_empty());
        assert_ne!(library.create_session(None, None).unwrap().id, chat.id);
        library.delete_bot(&bot.name).unwrap();
        assert!(library.bots().unwrap().is_empty());
        assert!(!library.bot_profile(&bot.name).unwrap().exists());
        assert!(library.bot_chat(&bot.name).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn owner_marker_propagates_lookup_errors_other_than_not_found() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let error = owner_marker(file.path(), "bot", None).unwrap_err();
        assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::NotADirectory);
    }

    #[test]
    fn only_matching_legacy_owner_is_adopted() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let bot = library.create_bot("Old Bot", "", "", "").unwrap();
        let profile = library.bot_profile(&bot.name).unwrap();
        let marker = profile.join(PROFILE_OWNER);
        let legacy = profile.join(LEGACY_OWNER);
        let bytes = fs::read(&marker).unwrap();
        fs::write(&legacy, &bytes).unwrap();
        let roster = library.read_roster().unwrap();
        assert!(library.checked_bot_profile(&roster, &bot.name).is_err());
        fs::remove_file(&marker).unwrap();
        fs::write(&legacy, br#"{"name":"old-bot","id":"other"}"#).unwrap();
        assert!(library.checked_bot_profile(&roster, &bot.name).is_err());
        assert!(legacy.exists() && !marker.exists());
        fs::write(&legacy, &bytes).unwrap();
        assert!(library.checked_bot_profile(&roster, &bot.name).unwrap().unwrap().1);
        assert_eq!(fs::read(marker).unwrap(), bytes);
        assert!(!legacy.exists());
        library.delete_bot(&bot.name).unwrap();
    }

    #[test]
    fn failed_profile_removal_keeps_roster_and_chat_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let bot = library.create_bot("Retry Helper", "", "", "🤖").unwrap();
        let chat = library.bot_chat(&bot.name).unwrap();
        let profile = library.bot_profile(&bot.name).unwrap();
        let owner = fs::read(profile.join(PROFILE_OWNER)).unwrap();
        fs::remove_dir_all(&profile).unwrap();
        fs::write(&profile, b"not a profile directory").unwrap();

        assert!(library.delete_bot(&bot.name).is_err());
        assert!(library.bots().unwrap().iter().any(|entry| entry.name == bot.name));
        let retained = library.session(&chat.id).unwrap();
        assert!(!retained.archived);
        assert_eq!(retained.bot.as_deref(), Some(bot.name.as_str()));

        fs::remove_file(&profile).unwrap();
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join(PROFILE_OWNER), owner).unwrap();
        library.delete_bot(&bot.name).unwrap();
        assert!(library.bots().unwrap().iter().all(|entry| entry.name != bot.name));
        assert!(!profile.exists());
        let archived = library.session(&chat.id).unwrap();
        assert!(archived.archived);
        assert_eq!(archived.bot, None);
        assert!(archived.title.contains("deleted bot"));
    }

    #[test]
    fn failed_host_cleanup_keeps_owned_bot_deletion_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let bot = library.create_bot("Helper", "", "", "").unwrap();
        let chat = library.bot_chat(&bot.name).unwrap();
        let profile = library.bot_profile(&bot.name).unwrap();
        assert!(library.delete_bot_with_cleanup(&bot.name, |_| bail!("Cleanup is busy")).is_err());
        assert!(profile.is_dir());
        assert_eq!(library.bots().unwrap().len(), 1);
        assert!(!library.session(&chat.id).unwrap().archived);
        assert!(library.read_roster().unwrap().profile_deletions.is_empty());
        let mut cleaned = false;
        library.delete_bot_with_cleanup(&bot.name, |home| {
            assert_eq!(home, profile);
            cleaned = true;
            Ok(())
        }).unwrap();
        assert!(cleaned);
        assert!(!profile.exists());
        assert!(library.session(&chat.id).unwrap().archived);
    }
}

/// A group chat (plugins/mercury-bots group-chat*): a named room of bots that
/// answer the user in turn. Its chat is a hidden session owned by "group:<id>".
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Group { pub id: String, pub name: String, pub members: Vec<String> }

#[derive(Default, Serialize, Deserialize)]
struct Groups { #[serde(default)] groups: Vec<Group> }

impl Library {
    fn groups_path(&self) -> PathBuf { self.root.join("groups.json") }
    /// Held across a read and rewrite of the group registry, so two windows editing groups at once
    /// cannot drop or revive each other's change.
    fn lock_groups(&self) -> Result<File> {
        let lock = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(self.root.join(".groups.lock"))?;
        fs2::FileExt::lock_exclusive(&lock).context("Could not lock the group chats")?;
        Ok(lock)
    }
    pub fn groups(&self) -> Result<Vec<Group>> {
        match fs::read(self.groups_path()) {
            Ok(bytes) => Ok(serde_json::from_slice::<Groups>(&bytes).context("Could not read group chats")?.groups),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }
    pub fn create_group(&self, name: &str, members: &[String]) -> Result<Group> {
        self.save_group(None, name, members, false)
    }

    /// Use stable bot registrations supplied by a gateway roster.
    pub fn create_registered_group(&self, name: &str, members: &[String]) -> Result<Group> {
        self.save_group(None, name, members, true)
    }

    pub fn update_registered_group(&self, id: &str, name: &str, members: &[String]) -> Result<Group> {
        self.save_group(Some(id), name, members, true)
    }

    fn save_group(&self, id: Option<&str>, name: &str, members: &[String], resolve_registrations: bool) -> Result<Group> {
        let name = name.trim();
        ensure!(!name.is_empty(), "Name the group chat");
        let _roster = self.lock_roster()?;
        let roster = self.read_roster()?;
        ensure!(members.len() >= 2, "A group chat needs at least two bots");
        let members = members.iter().map(|member| {
            let bot = if resolve_registrations {
                roster.bot_by_registration(member)
            } else {
                roster.bots.iter().find(|bot| &bot.name == member && !roster.profile_deletions.contains_key(member))
            };
            bot.map(|bot| bot.name.clone()).context("A selected bot no longer exists")
        }).collect::<Result<Vec<_>>>()?;
        let _groups = self.lock_groups()?;
        let mut all = self.groups()?;
        let group = if let Some(id) = id {
            let group = all.iter_mut().find(|group| group.id == id).context("This group chat no longer exists")?;
            group.name = name.into();
            group.members = members;
            group.clone()
        } else {
            let group = Group { id: new_id("group"), name: name.into(), members };
            all.push(group.clone());
            group
        };
        atomic_json(&self.groups_path(), &Groups { groups: all })?;
        Ok(group)
    }

    pub fn delete_group(&self, id: &str) -> Result<()> {
        // The chat is released before the group is removed: stopped in between, the group is still
        // listed and deleting it again finishes, rather than its chat being left owned by nothing.
        let _lock = self.lock_groups()?;
        let mut all = self.groups()?;
        all.retain(|g| g.id != id);
        self.with_catalog(true, |catalog| { release_group_chats(catalog, &all); Ok(()) })?;
        atomic_json(&self.groups_path(), &Groups { groups: all })
    }

    /// The group's one chat, resolved by its durable group ID.
    pub fn group_chat(&self, id: &str) -> Result<SessionSummary> {
        self.open_group_chat(id, true, true)
    }

    pub fn registered_group_chat(&self, id: &str, allow_create: bool) -> Result<SessionSummary> {
        self.open_group_chat(id, allow_create, false)
    }

    fn open_group_chat(&self, id: &str, allow_create: bool, local: bool) -> Result<SessionSummary> {
        let _lock = self.lock_groups()?;
        let group = self.groups()?.into_iter().find(|group| group.id == id).context("This group chat no longer exists")?;
        self.open_roster_chat(&format!("group:{id}"), &group.name, RosterAudience::Group { group_id: group.id }, allow_create, local)
    }

}

/// Archive and release every chat whose group is not in `groups`, so it shows in the chat list.
pub(crate) fn release_group_chats(catalog: &mut Catalog, groups: &[Group]) {
    for record in &mut catalog.sessions {
        let Some(id) = record.bot.as_deref().and_then(|owner| owner.strip_prefix("group:")) else { continue };
        if groups.iter().any(|group| group.id == id) { continue; }
        record.roster_audience.get_or_insert_with(|| RosterAudience::Group { group_id: id.to_owned() });
        record.archived = true;
        record.bot = None;
        record.member_readable = Some(false);
    }
}

#[cfg(test)]
mod group_tests {
    use super::*;
    #[test]
    fn a_deleted_bot_leaves_its_groups_and_a_renamed_bot_chat_keeps_its_history() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let names: Vec<_> = ["Ada", "Bo", "Cy"].iter().map(|n| library.create_bot(n, "", "", "").unwrap().name).collect();
        let group = library.create_group("Team", &names).unwrap();
        library.delete_bot(&names[2]).unwrap();
        let kept = library.groups().unwrap().into_iter().find(|g| g.id == group.id).unwrap();
        assert_eq!(kept.members, names[..2].to_vec(), "the group no longer names the deleted bot");

        let chat = library.bot_chat(&names[0]).unwrap();
        library.rename_session(&chat.id, "Planning").unwrap();
        assert_eq!(library.bot_chat(&names[0]).unwrap().id, chat.id, "the renamed chat is reopened, not replaced");
    }

    #[test]
    fn concurrent_group_edits_keep_every_change() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let names: Vec<_> = ["Ada", "Bo"].iter().map(|n| library.create_bot(n, "", "", "").unwrap().name).collect();
        std::thread::scope(|scope| {
            for n in 0..8 {
                let (root, names) = (dir.path(), &names);
                scope.spawn(move || Library::open(root).unwrap().create_group(&format!("Team {n}"), names).unwrap());
            }
        });
        assert_eq!(library.groups().unwrap().len(), 8, "no group was lost");
    }
    #[test]
    fn group_needs_two_bots_and_owns_one_hidden_chat() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let a = library.create_bot("Ada", "", "", "").unwrap();
        assert!(library.create_group("Solo", &[a.name.clone()]).is_err());
        let b = library.create_bot("Bo", "", "", "").unwrap();
        let group = library.create_group("Team", &[a.name.clone(), b.name.clone()]).unwrap();
        let chat = library.group_chat(&group.id).unwrap();
        assert_eq!(library.group_chat(&group.id).unwrap().id, chat.id);
        assert!(library.list_sessions(&SessionQuery::default()).unwrap().is_empty(), "group chats stay out of Sessions");
        library.delete_group(&group.id).unwrap();
        assert!(library.groups().unwrap().is_empty());
    }
}
