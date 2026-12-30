//! Active same-scope session lookup for prompt routing candidates.
use super::*;

#[derive(Deserialize)]
struct CatalogHead {
    version: u32,
    #[serde(default)]
    pinned_order: Vec<String>,
}

impl Library {
    /// Active, visible, non-bot sessions in `origin`'s project, bot and roster
    /// scope, ordered like `sessions(origin.project_id)`. Reads only the catalog
    /// head, matching session records and their directories instead of the
    /// whole catalog.
    pub fn scoped_sessions(&self, origin: &SessionSummary) -> Result<Vec<SessionSummary>> {
        if origin.bot.is_some() {
            return Ok(Vec::new());
        }
        self.holding_catalog(|| self.locked_scoped_sessions(origin))
    }

    fn locked_scoped_sessions(&self, origin: &SessionSummary) -> Result<Vec<SessionSummary>> {
        let mut db = db::open(&self.root)?;
        let filter = [
            (
                "project_id",
                match origin.project_id.as_deref() {
                    Some(id) => db::RecordFilter::Text(id.to_owned()),
                    None => db::RecordFilter::Null,
                },
            ),
            ("bot", db::RecordFilter::Null),
            ("archived", db::RecordFilter::Bool(false)),
            ("hidden", db::RecordFilter::Bool(false)),
        ];
        let Some((body, records)) = db::read_document_matching(&mut db, CATALOG, "session", &filter)? else {
            return self.locked_catalog(false, |catalog| self.scoped_summaries(catalog, origin));
        };
        let head: CatalogHead = serde_json::from_str(&body).context("Could not read the native conversation catalog")?;
        ensure!(head.version == 1, "Unsupported native catalog format {}", head.version);
        let Some((_, project_records)) = db::read_document_matching(&mut db, CATALOG, "project", &[])? else {
            return Err(anyhow::anyhow!("Could not read the native conversation catalog"));
        };
        let projects = project_records
            .into_iter()
            .map(|(_, body)| serde_json::from_str::<Project>(&body).context("Could not read the native conversation catalog"))
            .collect::<Result<Vec<_>>>()?;
        let mut sessions = Vec::with_capacity(records.len());
        let mut seen = HashSet::new();
        for (_, body) in records {
            #[cfg(test)]
            probe::bump(&probe::RECORDS);
            let record: SessionRecord = serde_json::from_str(&body).context("Could not read the native conversation catalog")?;
            ensure!(
                safe_id(&record.id) && seen.insert(record.id.clone()),
                "Invalid or duplicate conversation identifier in catalog"
            );
            #[cfg(test)]
            probe::bump(&probe::DIRECTORIES);
            if self.checked_directory(&record.id).is_err() {
                continue;
            }
            sessions.push(record);
        }
        let catalog = Catalog {
            projects,
            sessions,
            pinned_order: head.pinned_order,
            ..Catalog::default()
        };
        self.scoped_summaries(&catalog, origin)
    }

    fn scoped_summaries(&self, catalog: &Catalog, origin: &SessionSummary) -> Result<Vec<SessionSummary>> {
        if let Some(id) = origin.project_id.as_deref() {
            ensure_project(catalog, id)?;
        }
        let mut rows: Vec<SessionSummary> = catalog
            .sessions
            .iter()
            .filter(|record| {
                record.project_id == origin.project_id
                    && record.bot == origin.bot
                    && record.roster_audience == origin.roster_audience
                    && !record.archived
                    && !record.hidden
            })
            .map(|record| self.summary(record))
            .collect();
        catalog_snapshot::sort_sessions(&mut rows, &catalog.pinned_order);
        Ok(rows)
    }
}

#[cfg(test)]
pub(crate) mod probe {
    use std::cell::Cell;

    thread_local! {
        pub(crate) static RECORDS: Cell<usize> = const { Cell::new(0) };
        pub(crate) static DIRECTORIES: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn bump(counter: &'static std::thread::LocalKey<Cell<usize>>) {
        counter.with(|value| value.set(value.get() + 1));
    }

    pub(crate) fn reset() {
        RECORDS.with(|counter| counter.set(0));
        DIRECTORIES.with(|counter| counter.set(0));
    }

    pub(crate) fn records() -> usize {
        RECORDS.with(Cell::get)
    }

    pub(crate) fn directories() -> usize {
        DIRECTORIES.with(Cell::get)
    }
}

#[cfg(test)]
mod tests;
