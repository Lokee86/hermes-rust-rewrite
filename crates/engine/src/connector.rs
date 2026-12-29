//! Profile override of the existing HTTP MCP transport, scoped to the exact
//! configured URL. Environment-based setups keep working without migration.
//!
//! Named servers live in [`crate::mcp_store`]; this module owns the effective
//! view: the store file when present, otherwise the legacy single endpoint
//! (`mcp-endpoint.json`, migrated as the default server named `mcp` on first
//! mutation), otherwise the `MERCURY_MCP_URL` environment endpoint.
pub use crate::mcp::ClientMcp;
use crate::mcp::Mcp;
use anyhow::{Context,Result,ensure};
use reqwest::Url;
use serde::{Deserialize,Serialize};
use std::{collections::BTreeMap, fs, io::Write, path::Path};

/// Reopening the chat without its editor must not advertise frozen editor schemas.
pub(crate) fn snapshot_surface<'a>(scope: &'a str, clients: &[ClientMcp]) -> &'a str {
    if clients.is_empty() {
        scope
    } else {
        "native-client-mcp"
    }
}

/// Connect the tools lent by this client without changing the configured profile servers.
pub(crate) async fn client_servers(
    clients: &[ClientMcp],
    profile: &Path,
    native_enabled: bool,
    tools_enabled: bool,
) -> Result<Vec<Mcp>> {
    if clients.is_empty() {
        return Ok(Vec::new());
    }
    ensure!(
        native_enabled && tools_enabled,
        "This turn does not allow client MCP tools"
    );
    let mut seen = std::collections::BTreeSet::new();
    let mut servers = Vec::new();
    for client in clients {
        ensure!(seen.insert(&client.name), "Duplicate client MCP server");
        servers.push(client.connect(profile).await?);
    }
    Ok(servers)
}

#[derive(Default,Deserialize,Serialize,PartialEq)]
struct Endpoint {url:String,token:Option<String>}
#[derive(Clone,Default)]
pub struct Summary{pub url:String,pub has_token:bool,pub environment:bool}
fn read(root:&Path)->Result<Option<Endpoint>>{
    let path=root.join("mcp-endpoint.json");
    match fs::symlink_metadata(&path){
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(None),
        Err(e)=>Err(e.into()),
        Ok(metadata)=>{ensure!(metadata.is_file()&&metadata.len()<=32768,"Invalid MCP configuration file");Ok(Some(serde_json::from_reader(fs::File::open(path)?)?))}
    }
}
fn remove_legacy_endpoint(root: &Path) -> Result<()> {
    let removed = fs::remove_file(root.join("mcp-endpoint.json"));
    if crate::mcp_store::optional_file_result(removed)?.is_some() {
        crate::mcp_store::sync_parent_dir(root);
    }
    Ok(())
}

fn effective(root:&Path)->Result<(Endpoint,bool)>{
    match read(root)?{
        Some(ep)=>Ok((ep,false)),
        None=>Ok((Endpoint{url:crate::environment::nonempty("MERCURY_MCP_URL")?.unwrap_or_default(),token:crate::environment::var("MERCURY_MCP_TOKEN")?},true))
    }
}
pub fn summary(root:&Path)->Result<Summary>{
    if crate::mcp_store::exists(root){
        // servers() materializes an environment-sourced token, so a
        // migrated default entry reports its credential without any disk copy.
        let servers=servers(root)?;
        return Ok(match servers.iter().find(|server|server.name==crate::mcp_store::DEFAULT_NAME){
            Some(server)=>Summary{url:server.url.clone(),has_token:server.has_token(),environment:false},
            None=>Summary::default(),
        });
    }
    let (ep,environment)=effective(root)?;
    let url=if ep.url.is_empty(){String::new()}else{validated(&ep.url)?.to_string()};
    Ok(Summary{url,has_token:ep.token.as_deref().is_some_and(|s|!s.is_empty()),environment})
}
pub fn validated(url:&str)->Result<Url>{
    let url=Url::parse(url.trim()).context("Invalid MCP server URL")?;
    ensure!(url.scheme()=="https" || (url.scheme()=="http" && matches!(url.host_str(),Some("localhost"|"127.0.0.1"|"[::1]"))),"MCP requires HTTPS or a loopback HTTP endpoint");
    ensure!(url.host().is_some()&&url.username().is_empty()&&url.password().is_none()&&url.query().is_none()&&url.fragment().is_none(),"Enter an MCP URL without embedded credentials, query or fragment");
    Ok(url)
}
pub fn save(root:&Path,url:&str,new_key:&str,clear_key:bool)->Result<Summary>{
    let url=if url.trim().is_empty(){String::new()}else{validated(url)?.to_string()};
    // A fresh key is normalized exactly like every other credential
    // entry point (case-insensitive Bearer stripping included), so the
    // stored value can never be re-presented as a double Bearer.
    let new_key=if new_key.trim().is_empty(){String::new()}else{crate::mcp_store::normalize_credential(new_key)?};
    ensure!(url.len()<8192,"Endpoint URL is invalid");
    // Single lock ordering: the store lock is held before the
    // store/legacy check and before any legacy write, so a racing
    // migration can never split the two files' views of the endpoint.
    let store_lock=crate::mcp_store::lock_store(root)?;
    if crate::mcp_store::exists(root){
        // The named-server store owns the default entry now. The edit is
        // decided against the entry re-read inside the store lock, so a
        // token rotated concurrently is preserved, never overwritten by
        // a stale snapshot. Token rules mirror the legacy path (kept
        // only for the same URL); secret headers drop on a URL change
        // exactly like the token, plain headers survive.
        crate::mcp_store::mutate_locked(root,&store_lock,||servers(root),move|servers|{
            match servers.iter().position(|server|server.name==crate::mcp_store::DEFAULT_NAME){
                Some(index)=>{
                    if url.is_empty(){
                        servers.remove(index);
                    }else{
                        let entry=&mut servers[index];
                        let same=entry.url==url;
                        if clear_key{
                            entry.token=None;entry.env_token=false;
                        }else if !new_key.is_empty(){
                            entry.token=Some(new_key.to_owned());entry.env_token=false;
                        }else if !same{
                            entry.token=None;entry.env_token=false;
                        }
                        // A URL change drops secret headers exactly like
                        // the token; an explicit clear_key does the same
                        // even at the same URL (plain headers survive).
                        if !same||clear_key{
                            entry.headers.retain(|name,_|!crate::mcp_store::is_secret_header(name));
                        }
                        // A fresh key at the same URL is the sole
                        // credential of its kind: a stored Authorization
                        // header would present a second principal beside
                        // the token. Other secret headers are a distinct
                        // mechanism and survive, as in set_server_api_key.
                        if !clear_key&&!new_key.is_empty(){
                            entry.headers.retain(|name,_|!name.eq_ignore_ascii_case("authorization"));
                        }
                        if !same {
                            entry.entry_id=Some(crate::mcp_oauth::random(16));
                            entry.tools=None;
                        }
                        entry.url=url.clone();
                    }
                },
                None if !url.is_empty()=>{
                    let token=if clear_key||new_key.is_empty(){None}else{Some(new_key.to_owned())};
                    servers.push(crate::mcp_store::Server{name:crate::mcp_store::DEFAULT_NAME.to_owned(),entry_id:Some(crate::mcp_oauth::random(16)),tools:None,url:url.clone(),headers:BTreeMap::new(),token,env_token:false,enabled:true});
                },
                None=>{},
            }
            Ok(())
        })?;
        drop(store_lock);
        return summary(root);
    }
    let lock=fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(root.join("mcp-endpoint.lock"))?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let (old,environment)=effective(root)?;
    let same=validated(&old.url).is_ok_and(|old|old.as_str()==url);
    if environment&&same&&new_key.is_empty()&&!clear_key{
        // The environment endpoint is being saved unchanged: leave the
        // environment authoritative instead of pinning its token to disk.
        drop(lock);drop(store_lock);
        return summary(root);
    }
    let token=if clear_key||url.is_empty(){None}else if !new_key.is_empty(){Some(new_key.to_owned())}else if same{old.token}else{None};
    if url.is_empty(){
        // Clearing the legacy endpoint deletes its file under both locks
        // instead of writing an empty endpoint that would shadow the
        // environment forever.
        remove_legacy_endpoint(root)?;
        drop(lock);drop(store_lock);
        return summary(root);
    }
    let token=token.map(|token|if crate::secret::is_sealed(&token){Ok(token)}else{crate::secret::seal(root,&token)}).transpose()?;
    let endpoint=Endpoint{url,token};
    let mut temp=tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer_pretty(&mut temp,&endpoint)?;temp.flush()?;temp.as_file().sync_all()?;
    crate::history::persist_with_retry(temp,&root.join("mcp-endpoint.json"))?;
    // The rename has committed; a directory-sync failure is logged by
    // the helper and must not fail the save.
    crate::mcp_store::sync_parent_dir(root);
    drop(lock);drop(store_lock);
    summary(root)
}

/// Fill in the token of every environment-sourced entry from the current
/// environment. The value lives only in this in-memory view: the store
/// strips it again before persisting, so `MERCURY_MCP_TOKEN` rotation is
/// seen on the next read and no disk copy is ever made.
fn materialize_env_tokens(servers:&mut Vec<crate::mcp_store::Server>)->Result<()>{
    for server in servers.iter_mut(){
        if server.env_token{
            server.token=crate::environment::var("MERCURY_MCP_TOKEN")?;
        }
    }
    Ok(())
}

/// The effective named servers: store entries when a store file exists, else
/// the legacy single endpoint as `mcp` (or the environment endpoint as `mcp`
/// when no file exists), else none. Reads never write; the migration is
/// persisted by the first mutation through the store. An entry migrated
/// from the environment carries `env_token` and no persisted token; its
/// token here is the environment's current value.
pub fn servers(root:&Path)->Result<Vec<crate::mcp_store::Server>>{
    if crate::mcp_store::exists(root){
        let mut servers=crate::mcp_store::read(root)?;
        // An a844-pinned environment token on the default entry flips
        // back to env-sourced here, so this load view (and rotation)
        // behaves as if it had never been pinned.
        crate::mcp_store::normalize_pinned_env_token(&mut servers);
        materialize_env_tokens(&mut servers)?;
        return Ok(servers);
    }
    let (endpoint,environment)=effective(root)?;
    if endpoint.url.trim().is_empty(){return Ok(Vec::new())}
    let mut servers=vec![crate::mcp_store::Server{
        name:crate::mcp_store::DEFAULT_NAME.to_owned(),
        entry_id:None,
        tools:None,
        url:validated(&endpoint.url)?.to_string(),
        headers:BTreeMap::new(),
        // An environment-sourced token stays environment-sourced across
        // the migration instead of being pinned into the store file.
        token:if environment{None}else{endpoint.token},
        env_token:environment,
        enabled:true,
    }];
    materialize_env_tokens(&mut servers)?;
    Ok(servers)
}

pub fn server(root:&Path,name:&str)->Result<Option<crate::mcp_store::Server>>{
    Ok(servers(root)?.into_iter().find(|server|server.name==name))
}

/// Add a named HTTP server. `token` is a plain credential (the caller has
/// already stripped any `Bearer ` scheme); it is sealed into the store.
pub fn add_server(root:&Path,name:&str,url:&str,headers:BTreeMap<String,String>,token:Option<&str>,enabled:bool)->Result<crate::mcp_store::Server>{
    add_server_with_tools(root,name,url,headers,token,enabled,None)
}

/// Persist a named tool policy in the same locked write as its server.
pub fn add_server_with_tools(root:&Path,name:&str,url:&str,mut headers:BTreeMap<String,String>,token:Option<&str>,enabled:bool,tools:Option<crate::settings::McpToolFilter>)->Result<crate::mcp_store::Server>{
    if tools.is_some() {
        // Fail before publishing anything if the profile settings are unreadable.
        crate::settings::ProfileSettings::load(root)?;
    }
    let name=crate::mcp_store::validate_name(name)?;
    let url=validated(url)?.to_string();
    crate::mcp_store::normalize_header_names(&mut headers)?;
    crate::mcp_store::validate_new_headers(&headers)?;
    let token=token.map(crate::mcp_store::normalize_credential).transpose()?;
    // One credential only, enforced at the engine layer (the gateway's
    // strip is defense in depth): a token beside an Authorization header
    // would present two principals on the wire.
    if token.is_some(){
        headers.retain(|name,_|!name.eq_ignore_ascii_case("authorization"));
    }
    let base=servers(root)?;
    ensure!(!base.iter().any(|server|server.name==name),"server '{name}' already exists");
    let entry=crate::mcp_store::Server{name:name.clone(),entry_id:Some(crate::mcp_oauth::random(16)),tools,url,headers,token,env_token:false,enabled};
    let written=crate::mcp_store::mutate(root,||servers(root),move|servers|{let added=entry.name.clone();ensure!(!servers.iter().any(|server|server.name==added),"server '{added}' already exists");servers.push(entry);Ok(())})?;
    Ok(written.into_iter().find(|server|server.name==name).context("Added MCP server was not persisted")?)
}

pub fn remove_server(root:&Path,name:&str)->Result<bool>{
    // A corrupt store refuses every mutation, so the remove verb is its
    // repair path: clear the unreadable file and report the removal. The
    // repair deletes the whole store, so only the default name may
    // trigger it; any other name refuses with a clear error and leaves
    // the file untouched. The boolean is decided from the entries seen
    // inside the store lock, so a racing removal reports false instead
    // of a fabricated success.
    let base=match servers(root){
        Ok(servers)=>servers,
        Err(_) if crate::mcp_store::exists(root)=>{
            ensure!(name==crate::mcp_store::DEFAULT_NAME,"cannot repair a corrupt MCP server store by removing '{name}'; remove 'mcp' to clear the store");
            return crate::mcp_store::remove_corrupt(root);
        },
        Err(error)=>return Err(error),
    };
    // An already-empty parsed store shadows the legacy/environment
    // fallback forever, so removing against it can be the repair: clear
    // the file under the lock and report success (the fallback then
    // resumes, by design) — but only as a legitimate retry, when `name`
    // is recorded in the store's tombstone as the removal that emptied
    // it. Any other name is not found (`false`, mapping to 4064 at the
    // gateway) and the tombstone stays intact. Emptying a non-empty
    // store never reaches here — it writes the empty tombstone file.
    if base.is_empty() {
        // Recheck under the lock and leave any newly added server alone.
        return crate::mcp_store::clear_empty_store(root, name);
    }
    // Recheck under the lock. A racing removal must not rewrite its tombstone.
    let lock = crate::mcp_store::lock_store(root)?;
    let mut removed = false;
    crate::mcp_store::mutate_locked_conditional(root, &lock, || servers(root), |entries| {
        let Some(index) = entries.iter().position(|server| server.name == name) else {
            return Ok(false);
        };
        entries.remove(index);
        removed = true;
        Ok(true)
    })?;
    Ok(removed)
}

/// Remove `name` only if the entry currently stored under that name is
/// still the exact snapshot (`url` + sealed `token`) the caller added,
/// decided inside the store lock together with the delete: a same-named
/// replacement committed concurrently is a different server and is
/// preserved. An empty or mismatched store is a no-op `false` — nothing
/// is written and the empty-store clear is never triggered, so a stale
/// conditional removal cannot resurrect the legacy/environment fallback.
pub fn remove_server_matching(root:&Path,name:&str,url:&str,sealed_token:Option<&str>)->Result<bool>{
    let lock=crate::mcp_store::lock_store(root)?;
    let mut removed=false;
    crate::mcp_store::mutate_locked_conditional(root,&lock,||servers(root),|servers|{
        if servers.iter().any(|server|server.name==name&&server.url==url&&server.token.as_deref()==sealed_token){
            servers.retain(|server|server.name!=name);
            removed=true;
            Ok(true)
        }else{
            Ok(false)
        }
    })?;
    Ok(removed)
}

/// Set `name`'s sealed credential only if the entry currently stored
/// under that name still has `expected_url`, decided inside the store
/// lock together with the write: a same-named entry whose URL changed
/// since the caller snapshot it (an OAuth flow's resource) is a different
/// server and is left untouched. Returns `None` — having written
/// nothing — on a URL mismatch or a missing entry.
pub fn set_server_api_key_if_url_matches(root:&Path,name:&str,value:&str,expected_url:&str)->Result<Option<crate::mcp_store::Server>>{
    let token=crate::mcp_store::normalize_credential(value)?;
    let lock=crate::mcp_store::lock_store(root)?;
    let mut matched=false;
    let written=crate::mcp_store::mutate_locked_conditional(root,&lock,||servers(root),|servers|{
        match servers.iter_mut().find(|server|server.name==name){
            Some(entry) if entry.url==expected_url=>{
                entry.token=Some(token);
                entry.env_token=false;
                entry.headers.retain(|header,_|!header.eq_ignore_ascii_case("authorization"));
                matched=true;
                Ok(true)
            },
            _=>Ok(false),
        }
    })?;
    Ok(if matched{written.into_iter().find(|server|server.name==name)}else{None})
}

/// Use one at-rest view for OAuth admission and the subsequent locked comparison.
pub(crate) fn stored_server(root:&Path,name:&str)->Result<Option<crate::mcp_store::Server>>{
    let entries=if crate::mcp_store::exists(root){crate::mcp_store::read(root)?}else{servers(root)?};
    Ok(entries.into_iter().find(|server|server.name==name))
}

/// Set `name`'s sealed credential only if the entry currently stored
/// under that name still matches `snapshot` exactly (URL, sealed token,
/// env-sourced flag, enabled flag, Authorization header), decided
/// inside the store lock together with the write. A credential
/// installed after the snapshot — same URL or not — is a different
/// credential shape and is left untouched. Returns `None` — having
/// written nothing — on a snapshot mismatch or a missing entry.
pub fn set_server_api_key_if_snapshot_matches(root:&Path,name:&str,value:&str,snapshot:&crate::mcp_store::CredentialSnapshot)->Result<Option<crate::mcp_store::Server>>{
    let token=crate::mcp_store::normalize_credential(value)?;
    let lock=crate::mcp_store::lock_store(root)?;
    let mut matched=false;
    let written=crate::mcp_store::mutate_locked_conditional(root,&lock,||servers(root),|servers|{
        match servers.iter_mut().find(|server|server.name==name){
            Some(entry) if snapshot.matches(entry)=>{
                entry.token=Some(token);
                entry.env_token=false;
                entry.headers.retain(|header,_|!header.eq_ignore_ascii_case("authorization"));
                matched=true;
                Ok(true)
            },
            _=>Ok(false),
        }
    })?;
    Ok(if matched{written.into_iter().find(|server|server.name==name)}else{None})
}

pub fn set_server_api_key(root:&Path,name:&str,value:&str)->Result<crate::mcp_store::Server>{
    let token=crate::mcp_store::normalize_credential(value)?;
    let base=servers(root)?;
    ensure!(base.iter().any(|server|server.name==name),"server '{name}' not found");
    let written=crate::mcp_store::mutate(root,||servers(root),move|servers|{
        let entry=servers.iter_mut().find(|server|server.name==name).with_context(||format!("server '{name}' not found"))?;
        entry.token=Some(token);
        entry.env_token=false;
        // The token is now the sole credential: a stored Authorization
        // header would present a second, possibly different principal.
        entry.headers.retain(|header,_|!header.eq_ignore_ascii_case("authorization"));
        Ok(())
    })?;
    Ok(written.into_iter().find(|server|server.name==name).context("Updated MCP server was not persisted")?)
}

/// Expand `${VAR}` header templates from the process environment (the
/// upstream config shape); an unset variable stays literal.
fn expand_header(value:&str)->String{
    let mut out=String::with_capacity(value.len());
    let mut rest=value;
    while let Some((before, after))=rest.split_once("${"){
        out.push_str(before);
        match after.find('}'){
            Some(end) if !after[..end].is_empty()&&after[..end].chars().all(|c|c.is_ascii_alphanumeric()||c=='_')=>{
                match crate::environment::var(&after[..end]){
                    Ok(Some(resolved))=>out.push_str(&resolved),
                    _=>{out.push_str("${");out.push_str(&after[..end]);out.push('}');}
                }
                rest=&after[end+1..];
            }
            _=>{out.push_str("${");rest=after;}
        }
    }
    out.push_str(rest);
    out
}

fn entry_filter(entry:&crate::mcp_store::Server,settings:&crate::settings::ProfileSettings)->crate::settings::McpToolFilter{
    entry.tools.as_ref().or_else(||settings.mcp_server_settings.get(&entry.url).map(|s|&s.tools)).cloned().unwrap_or_default()
}

async fn connect_entry(root:&Path,entry:&crate::mcp_store::Server)->Result<Option<Mcp>>{
    if entry.url.trim().is_empty()||!entry.enabled{return Ok(None)}
    // An environment-sourced token is re-read from the environment at
    // connect time; a stored token is unsealed. Only secret-named header
    // values are unsealed (the same pattern list that seals them), and
    // unsealing precedes `${VAR}` expansion; plain headers pass verbatim
    // even when their value merely looks sealed, so a sealed-looking
    // plain value is never fed to the unsealer.
    let token=if entry.env_token{
        crate::environment::var("MERCURY_MCP_TOKEN")?
    }else{
        entry.token.as_deref().map(crate::secret::unseal).transpose()?
    };
    let url=validated(&entry.url)?;
    let headers=entry.headers.iter().map(|(name,value)|{
        let plain=if crate::mcp_store::is_secret_header(name){crate::secret::unseal(value)?}else{value.clone()};
        Ok((name.clone(),expand_header(&plain)))
    }).collect::<Result<Vec<_>>>()?;
    // A new credential can select a different principal at the same URL,
    // so the resolved token and every resolved header value take part in
    // the snapshot owner identity.
    let mut owner_parts:Vec<&str>=vec!["profile MCP"];
    if entry.name!=crate::mcp_store::DEFAULT_NAME{owner_parts.push(&entry.name);}
    if let Some(id)=entry.entry_id.as_deref(){owner_parts.push(id);}
    owner_parts.push(url.as_str());
    owner_parts.push(token.as_deref().unwrap_or_default());
    for (name,value) in &headers{
        owner_parts.push(name);
        owner_parts.push(value);
    }
    let owner=crate::prompt_snapshot::identity(&owner_parts);
    let name=entry.name.clone();
    let filter=entry_filter(entry,&crate::settings::ProfileSettings::load(root)?);
    let mut server=Mcp::connect_http(url.as_str(),token,headers,&entry.name).await?;
    server.filter_tools(filter.clone());
    let snapshot=entry.clone();
    Ok(Some(server.bound(root,owner,move|profile,settings|{
        settings.connect_profile_mcp()
            && entry_filter(&snapshot,settings)==filter
            && servers(profile).is_ok_and(|current|current.iter().find(|server|server.name==name)==Some(&snapshot))
    })))
}

pub(crate) async fn connect(root:&Path)->Result<Option<Mcp>>{
    match server(root,crate::mcp_store::DEFAULT_NAME)?{
        Some(entry)=>connect_entry(root,&entry).await,
        None=>Ok(None),
    }
}

/// Connect every enabled named server for one turn. A server that fails is
/// skipped (and reported in the second element) without affecting the rest.
pub(crate) async fn connect_all(root:&Path)->Result<(Vec<Mcp>,bool)>{
    let mut connected=Vec::new();
    let mut failed=false;
    for entry in servers(root)?{
        if !entry.enabled{continue}
        match connect_entry(root,&entry).await{
            Ok(Some(server))=>connected.push(server),
            Ok(None)=>{},
            Err(error)=>{failed=true;eprintln!("MCP server '{}' unavailable: {error:#}",entry.name);}
        }
    }
    Ok((connected,failed))
}

pub async fn discover(root:&Path)->Result<Vec<String>>{
    let mut server=connect(root).await?.context("Configure an MCP server first")?;
    let names=server.specs().iter().filter_map(|s|s["function"]["name"].as_str().map(str::to_owned)).collect();
    server.close().await;Ok(names)
}
/// Connect once, list the server's tools and disconnect: the `mcp.servers.test` probe.
pub async fn probe(root:&Path)->Result<Vec<serde_json::Value>>{
    probe_named(root,crate::mcp_store::DEFAULT_NAME).await
}
/// The `mcp.servers.test` probe for one named server.
pub async fn probe_named(root:&Path,name:&str)->Result<Vec<serde_json::Value>>{
    let entry=server(root,name)?.context("Configure an MCP server first")?;
    let mut server=connect_entry(root,&entry).await?.context("Configure an MCP server first")?;
    let tools=server.tool_summaries();
    server.close().await;Ok(tools)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server with three tools that answers without credentials.
    async fn three_tools() -> String {
        use axum::{Json, Router, response::IntoResponse, routing::post};
        let route = post(|Json(msg): Json<serde_json::Value>| async move {
            let reply = |result: serde_json::Value| {
                Json(serde_json::json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response()
            };
            match msg["method"].as_str().unwrap_or_default() {
                "initialize" => reply(serde_json::json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})),
                "tools/list" => {
                    let tools = ["read_file", "write_file", "delete_file"]
                        .map(|name| serde_json::json!({"name":name,"inputSchema":{"type":"object"}}));
                    reply(serde_json::json!({ "tools": tools }))
                }
                _ => axum::http::StatusCode::ACCEPTED.into_response(),
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
        url
    }

    #[tokio::test]
    async fn a_filtered_tool_is_neither_offered_nor_callable() {
        let dir = tempfile::tempdir().unwrap();
        let url = three_tools().await;
        save(dir.path(), &url, "", false).unwrap();
        let canonical = validated(&url).unwrap().to_string();
        let filter = |tools: serde_json::Value| {
            let settings = serde_json::json!({"mcp_server_settings":{(canonical.clone()):{"tools":tools}}});
            crate::settings::ProfileSettings::update(dir.path(), settings.as_object().unwrap()).unwrap();
        };
        let names = |dir: &Path| {
            let dir = dir.to_owned();
            async move {
                let mut names = discover(&dir).await.unwrap();
                names.sort();
                names
            }
        };
        assert_eq!(names(dir.path()).await, ["mcp__delete_file", "mcp__read_file", "mcp__write_file"]);

        filter(serde_json::json!({"exclude":["delete_*"]}));
        assert_eq!(names(dir.path()).await, ["mcp__read_file", "mcp__write_file"]);
        let mut server = connect(dir.path()).await.unwrap().unwrap();
        assert!(!server.contains("mcp__delete_file"));
        assert!(server.call("mcp__delete_file", &serde_json::json!({})).await.is_err());
        // A turn lists the tools again before each call; the filter still applies.
        server.refresh_tools().await.unwrap();
        assert!(!server.contains("mcp__delete_file"));
        assert!(server.contains("mcp__write_file"));
        let current = || server.current(dir.path(), &crate::settings::ProfileSettings::load(dir.path()).unwrap());
        assert!(current());
        filter(serde_json::json!({"include":["read_file"]}));
        assert!(!current(), "the previous connection must not authorize a newly excluded tool");
        server.close().await;

        // include wins over exclude, and an empty include keeps nothing.
        filter(serde_json::json!({"include":["read_file"],"exclude":["read_file"]}));
        assert_eq!(names(dir.path()).await, ["mcp__read_file"]);
        filter(serde_json::json!({"include":[]}));
        assert!(names(dir.path()).await.is_empty());
    }

    #[test]
    fn the_saved_token_is_encrypted_and_kept_until_the_server_changes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        // Saved as text by an earlier version.
        fs::write(dir.path().join("mcp-endpoint.json"), r#"{"url":"https://mcp.example/mcp","token":"fixture-token"}"#).unwrap();
        assert!(summary(dir.path()).unwrap().has_token);
        assert!(save(dir.path(), "https://mcp.example/mcp", "", false).unwrap().has_token);
        for _ in 0..2 {
            let text = fs::read_to_string(dir.path().join("mcp-endpoint.json")).unwrap();
            assert!(!text.contains("fixture-token"), "{text}");
            let token = effective(dir.path()).unwrap().0.token.unwrap();
            assert!(crate::secret::unseal(&token).unwrap() == "fixture-token", "stored fixture credential did not match");
            save(dir.path(), "https://mcp.example/mcp", "", false).unwrap();
        }
        assert!(!save(dir.path(), "https://other.example/mcp", "", false).unwrap().has_token);
    }

    #[test]
    fn legacy_endpoint_migrates_as_the_default_named_server() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        fs::write(root.join("mcp-endpoint.json"), r#"{"url":"https://mcp.example/mcp","token":"fixture-token"}"#).unwrap();
        let migrated = servers(root).unwrap();
        assert_eq!(migrated.len(), 1);
        assert_eq!(migrated[0].name, "mcp");
        assert!(migrated[0].has_token());
        assert!(!crate::mcp_store::exists(root), "reads must not write the store");

        // The first mutation persists the migration with the token sealed.
        add_server(root, "files", "http://127.0.0.1:9/mcp", BTreeMap::new(), None, true).unwrap();
        let text = fs::read_to_string(root.join("mcp-servers.json")).unwrap();
        assert!(!text.contains("fixture-token"), "{text}");
        let now = servers(root).unwrap();
        assert_eq!(now.len(), 2);
        assert_eq!(
            crate::secret::unseal(now[0].token.as_deref().unwrap()).unwrap(),
            "fixture-token"
        );
        assert_eq!(summary(root).unwrap().url, "https://mcp.example/mcp");

        // The legacy save path now edits the store's default entry.
        assert!(save(root, "https://mcp.example/mcp", "", false).unwrap().has_token);
        assert_eq!(servers(root).unwrap().len(), 2);
        assert!(!save(root, "https://other.example/mcp", "", false).unwrap().has_token);

        let keyed = set_server_api_key(root, "files", "Bearer files-secret").unwrap();
        assert!(keyed.has_token());
        let text = fs::read_to_string(root.join("mcp-servers.json")).unwrap();
        assert!(!text.contains("files-secret"), "{text}");
        assert_eq!(
            crate::secret::unseal(servers(root).unwrap()[1].token.as_deref().unwrap()).unwrap(),
            "files-secret"
        );

        assert!(remove_server(root, "mcp").unwrap());
        assert_eq!(summary(root).unwrap().url, "");
        assert!(!remove_server(root, "mcp").unwrap());
        assert!(set_server_api_key(root, "mcp", "x").is_err());
        assert!(add_server(root, "files", "http://127.0.0.1:9/mcp", BTreeMap::new(), None, true).is_err());
    }

    #[derive(Default)]
    struct Sessions {
        opens: std::sync::Mutex<Vec<String>>,
        listings: std::sync::Mutex<Vec<String>>,
        calls: std::sync::Mutex<Vec<String>>,
        expire: tokio::sync::Notify,
    }

    async fn restarting_server() -> (String, std::sync::Arc<Sessions>) {
        use axum::{
            Json, Router,
            extract::State,
            http::{HeaderMap, StatusCode},
            response::IntoResponse,
            routing::post,
        };
        use serde_json::{Value, json};
        use std::sync::Arc;
        let records = Arc::new(Sessions::default());
        let handler = post(|State(service): State<Arc<Sessions>>, headers: HeaderMap, Json(msg): Json<Value>| async move {
            let reply = |result: Value| Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result}));
            let session = headers.get("mcp-session-id").map(|h|h.to_str().unwrap()).unwrap_or_default();
            match msg["method"].as_str().unwrap() {
                "initialize" => {
                    assert!(session.is_empty());
                    let mut opens = service.opens.lock().unwrap();
                    opens.push(headers["authorization"].to_str().unwrap().to_owned());
                    let result = json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{},"resources":{}}});
                    ([("mcp-session-id",format!("s{}",opens.len()))],reply(result)).into_response()
                }
                "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
                "tools/list" => {
                    let mut listings = service.listings.lock().unwrap();
                    if listings.iter().any(|id| id == session) {
                        service.expire.notify_one();
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    listings.push(session.into());
                    reply(json!({"tools":[
                        {"name":"read","description":session,"inputSchema":{"type":"object"}},
                        {"name":"write","inputSchema":{"type":"object"}}
                    ]})).into_response()
                }
                "tools/call" => {
                    service.calls.lock().unwrap().push(session.into());
                    if session == "s1" {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    reply(json!({"handled":session})).into_response()
                }
                method => panic!("unexpected method {method}"),
            }
        }).delete(||async{StatusCode::NO_CONTENT});
        let router = Router::new()
            .route("/mcp", handler)
            .with_state(records.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (url, records)
    }

    #[tokio::test]
    async fn discovery_can_restart_once_and_preserves_filters_but_refreshes_specs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (url, records) = restarting_server().await;
        let filter = crate::settings::McpToolFilter {
            include: Some(vec!["read".into(), "list_resources".into()]),
            exclude: vec![],
        };
        let entry = add_server_with_tools(
            root,
            "files",
            &url,
            BTreeMap::new(),
            Some("first"),
            true,
            Some(filter),
        )
        .unwrap();
        let mut server = connect_entry(root, &entry).await.unwrap().unwrap();
        let owner = server.owner().unwrap().to_owned();
        let spec = server
            .specs()
            .into_iter()
            .find(|s| s["function"]["name"] == "files__read")
            .unwrap();
        assert!(server.matches_spec("files__read", &spec));
        let settings = crate::settings::ProfileSettings::load(root).unwrap();
        let other = tempfile::tempdir().unwrap();
        fs::copy(
            root.join("mcp-servers.json"),
            other.path().join("mcp-servers.json"),
        )
        .unwrap();
        assert!(!server.current(other.path(), &settings));

        server.refresh_tools().await.unwrap();
        assert!(server.current(root, &settings));
        assert_eq!(server.owner(), Some(owner.as_str()));
        assert!(!server.matches_spec("files__read", &spec));
        assert!(server.contains("files__list_resources"));
        assert!(!server.contains("files__write"));
        assert!(!server.contains("files__read_resource"));
        assert_eq!(server.specs().len(), 2);
        assert_eq!(*records.listings.lock().unwrap(), ["s1", "s2"]);
        assert!(server.refresh_tools().await.is_err());
        assert!(server.refresh_tools().await.is_err());
        assert!(
            server
                .call("files__read", &serde_json::json!({}))
                .await
                .is_err()
        );
        assert_eq!(
            *records.opens.lock().unwrap(),
            ["Bearer first", "Bearer first"]
        );
        assert!(records.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rotation_during_discovery_denies_the_old_connection_and_never_replays() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (url, records) = restarting_server().await;
        let entry = add_server(root, "files", &url, BTreeMap::new(), Some("prior"), true).unwrap();
        let mut old = connect_entry(root, &entry).await.unwrap().unwrap();
        let mut other = connect_entry(root, &entry).await.unwrap().unwrap();
        let args = serde_json::json!({});
        let failure = old.call("files__read", &args).await.unwrap_err();
        assert!(failure.to_string().contains("404"));
        let refresh = other.refresh_tools();
        tokio::pin!(refresh);
        tokio::select! {
            _ = records.expire.notified() => {}
            result = &mut refresh => panic!("unexpected refresh before rotation {result:?}"),
        }
        let new_entry = set_server_api_key(root, "files", "rotated").unwrap();
        assert!(refresh.await.is_err());
        assert!(old.refresh_tools().await.is_err());
        assert_eq!(
            *records.opens.lock().unwrap(),
            ["Bearer prior", "Bearer prior"]
        );
        assert_eq!(*records.calls.lock().unwrap(), ["s1"]);

        let mut current = connect_entry(root, &new_entry).await.unwrap().unwrap();
        assert_ne!(old.owner(), current.owner());
        assert_eq!(
            current.call("files__read", &args).await.unwrap()["handled"],
            "s3"
        );
        assert_eq!(
            *records.opens.lock().unwrap(),
            ["Bearer prior", "Bearer prior", "Bearer rotated"]
        );
        assert_eq!(*records.calls.lock().unwrap(), ["s1", "s3"]);
    }

    #[tokio::test]
    async fn a_bound_connection_is_retired_when_its_named_entry_is_recreated() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let url = three_tools().await;
        let filter = crate::settings::McpToolFilter { include: Some(vec!["read_file".into()]), exclude: vec![] };
        let add = || add_server_with_tools(root, "viewer", &url, BTreeMap::new(), None, true, Some(filter.clone())).unwrap();
        let first = add();
        let connection = connect_entry(root, &first).await.unwrap().unwrap();
        let expected = crate::prompt_snapshot::identity(&[
            "profile MCP", "viewer", first.entry_id.as_deref().unwrap(), &first.url, "",
        ]);
        assert_eq!(connection.owner(), Some(expected.as_str()));
        let settings = crate::settings::ProfileSettings::load(root).unwrap();
        assert!(connection.current(root, &settings));
        assert!(remove_server(root, "viewer").unwrap());
        let replacement = add();
        assert_ne!(first.entry_id, replacement.entry_id);
        assert!(!connection.current(root, &settings));
    }

    #[tokio::test]
    async fn clearing_an_absent_default_leaves_a_disabled_named_server_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let url = three_tools().await;
        add_server(root, "offline", &url, BTreeMap::new(), None, false).unwrap();
        save(root, "", "", true).unwrap();
        let saved = servers(root).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "offline");
        assert!(!saved[0].enabled);
        assert!(connect_entry(root, &saved[0]).await.unwrap().is_none());

        // An explicit clear wins even if a stale key accompanied the new default.
        let default = save(root, &url, "stale-fixture-key", true).unwrap();
        assert!(!default.has_token);
        assert_eq!(servers(root).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn named_servers_connect_per_turn_with_their_own_filters() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let alpha_url = three_tools().await;
        let beta_url = three_tools().await;
        add_server(root, "alpha", &alpha_url, BTreeMap::new(), None, true).unwrap();
        add_server(root, "beta", &beta_url, BTreeMap::new(), None, true).unwrap();
        let beta_canonical = validated(&beta_url).unwrap().to_string();
        let filter = crate::settings::McpToolFilter {
            include: Some(vec!["read_file".into()]),
            ..Default::default()
        };
        let updated = crate::settings::ProfileSettings::set_mcp_server_tools(root, &beta_canonical, filter.clone()).unwrap();
        assert_eq!(updated.mcp_server_settings[&beta_canonical].tools, filter);

        let (mut connected, failed) = connect_all(root).await.unwrap();
        assert!(!failed);
        assert_eq!(connected.len(), 2);
        let mut exposed: Vec<String> = connected
            .iter()
            .flat_map(|server| server.specs().into_iter().filter_map(|spec| spec["function"]["name"].as_str().map(str::to_owned)).collect::<Vec<_>>())
            .collect();
        exposed.sort();
        assert_eq!(
            exposed,
            [
                "alpha__delete_file", "alpha__read_file", "alpha__write_file",
                "beta__read_file",
            ]
        );
        let settings = crate::settings::ProfileSettings::load(root).unwrap();
        assert!(connected.iter().all(|server| server.current(root, &settings)));
        assert!(remove_server(root, "beta").unwrap());
        assert!(
            connected.iter().any(|server| !server.current(root, &settings)),
            "removing a server must unbind its live connection"
        );
        for server in &mut connected {
            server.close().await;
        }

        let probed = probe_named(root, "alpha").await.unwrap();
        assert_eq!(probed.len(), 3);
        assert!(probe_named(root, "beta").await.is_err());
    }

    #[test]
    fn environment_endpoint_is_shadowed_by_file_then_store() {
        const CHILD: &str = "MERCURY_TEST_MCP_ENV_PRECEDENCE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            // No file and no store: the environment endpoint is the default.
            let env_summary = summary(root).unwrap();
            assert_eq!(env_summary.url, "http://127.0.0.1:4321/mcp");
            assert!(env_summary.environment);
            assert!(save(root, &env_summary.url, "", false).unwrap().environment);
            assert!(!root.join("mcp-endpoint.json").exists());
            assert!(!save(root, &env_summary.url, "", true).unwrap().environment);
            assert_eq!(servers(root).unwrap()[0].url, "http://127.0.0.1:4321/mcp");
            // A legacy file shadows the environment, as before.
            fs::write(root.join("mcp-endpoint.json"), r#"{"url":"https://file.example/mcp"}"#).unwrap();
            let file_summary = summary(root).unwrap();
            assert_eq!(file_summary.url, "https://file.example/mcp");
            assert!(!file_summary.environment);
            // Migrating into the store keeps the file's endpoint, not the env's.
            add_server(root, "other", "http://127.0.0.1:9/mcp", BTreeMap::new(), None, true).unwrap();
            let stored = servers(root).unwrap();
            assert_eq!(stored[0].name, "mcp");
            assert_eq!(stored[0].url, "https://file.example/mcp");
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "connector::tests::environment_endpoint_is_shadowed_by_file_then_store"])
            .env(CHILD, "1")
            .env("MERCURY_MCP_URL", "http://127.0.0.1:4321/mcp")
            .env_remove("HERMES_RUST_MCP_URL")
            .env_remove("MERCURY_MCP_TOKEN")
            .env_remove("HERMES_RUST_MCP_TOKEN")
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr),
        );
    }

    #[test]
    fn emptying_the_store_does_not_resurrect_the_legacy_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        fs::write(root.join("mcp-endpoint.json"), r#"{"url":"https://mcp.example/mcp","token":"fixture-token"}"#).unwrap();
        add_server(root, "files", "http://127.0.0.1:9/mcp", BTreeMap::new(), None, true).unwrap();
        assert!(crate::mcp_store::exists(root));
        assert!(remove_server(root, "files").unwrap());
        assert!(crate::mcp_store::exists(root), "the migrated default entry remains");
        assert!(remove_server(root, "mcp").unwrap());
        assert!(
            crate::mcp_store::exists(root),
            "an emptied store is written empty under the lock, shadowing the legacy endpoint"
        );
        assert!(servers(root).unwrap().is_empty(), "the legacy endpoint must not resurrect");
        assert_eq!(summary(root).unwrap().url, "");
        assert!(!summary(root).unwrap().has_token);
        // The empty file is tombstoned with "mcp", the removal that
        // emptied it. A ghost remove — "files" never emptied the store,
        // and "ghost" never existed — refuses and leaves the tombstone
        // intact, so the legacy endpoint does not resurrect.
        assert!(!remove_server(root, "files").unwrap());
        assert!(crate::mcp_store::exists(root), "a ghost remove leaves the tombstone intact");
        assert!(servers(root).unwrap().is_empty());
        assert_eq!(summary(root).unwrap().url, "");
        assert!(!remove_server(root, "ghost").unwrap());
        assert!(crate::mcp_store::exists(root));
        // A same-name retry is the legitimate repair: it clears the
        // file and reports success, and only then does the legacy
        // fallback resume (by design).
        assert!(remove_server(root, "mcp").unwrap());
        assert!(!crate::mcp_store::exists(root));
        let resumed = servers(root).unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].name, "mcp");
        assert_eq!(resumed[0].url, "https://mcp.example/mcp");
        assert_eq!(resumed[0].token.as_deref(), Some("fixture-token"));
        assert_eq!(summary(root).unwrap().url, "https://mcp.example/mcp");
    }

    #[test]
    fn save_preserves_a_rotated_token_and_drops_secret_headers_on_url_change() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        let headers = BTreeMap::from([
            ("x-trace".to_owned(), "on".to_owned()),
            ("x-api-key".to_owned(), "header-secret".to_owned()),
        ]);
        let filter = crate::settings::McpToolFilter { include: Some(vec!["read_file".into()]), exclude: vec![] };
        let first = add_server_with_tools(
            root, "mcp", "https://mcp.example/mcp", headers, Some("first-secret"), true, Some(filter),
        ).unwrap();
        set_server_api_key(root, "mcp", "rotated-secret").unwrap();
        // Saving the same URL with no new key must not clobber the rotation.
        save(root, "https://mcp.example/mcp", "", false).unwrap();
        let entry = server(root, "mcp").unwrap().unwrap();
        assert_eq!(
            crate::secret::unseal(entry.token.as_deref().unwrap()).unwrap(),
            "rotated-secret"
        );
        assert_eq!(
            crate::secret::unseal(&entry.headers["x-api-key"]).unwrap(),
            "header-secret"
        );
        assert_eq!(entry.entry_id, first.entry_id);
        assert_eq!(entry.tools, first.tools);
        // A different endpoint must get a new identity and no inherited tool permissions.
        save(root, "https://other.example/mcp", "", false).unwrap();
        let entry = server(root, "mcp").unwrap().unwrap();
        assert_ne!(entry.entry_id, first.entry_id);
        assert!(entry.tools.is_none());
        assert!(!entry.has_token());
        assert!(!entry.headers.contains_key("x-api-key"));
        assert_eq!(entry.headers["x-trace"], "on");
        save(root, "https://other.example/mcp", "new-secret", false).unwrap();
        let entry = server(root, "mcp").unwrap().unwrap();
        assert_eq!(
            crate::secret::unseal(entry.token.as_deref().unwrap()).unwrap(),
            "new-secret"
        );
        // An explicit same-URL clear_key also drops secret headers;
        // plain headers survive.
        crate::mcp_store::mutate(root, || servers(root), |servers| {
            let entry = servers.iter_mut().find(|server| server.name == "mcp").unwrap();
            entry.headers.insert("x-api-key".to_owned(), "clear-secret".to_owned());
            Ok(())
        })
        .unwrap();
        save(root, "https://other.example/mcp", "", true).unwrap();
        let entry = server(root, "mcp").unwrap().unwrap();
        assert!(!entry.has_token());
        assert!(!entry.headers.contains_key("x-api-key"), "clear_key must drop secret headers at the same URL");
        assert_eq!(entry.headers["x-trace"], "on");
    }

    #[test]
    fn save_strips_the_bearer_scheme_from_a_new_key() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        // Legacy (no-store) branch: the scheme is stripped identically to
        // normalize_credential, case-insensitively, so the stored value
        // is never presented as a double Bearer.
        assert!(save(root, "https://mcp.example/mcp", "BEARER saved-secret", false).unwrap().has_token);
        let endpoint: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join("mcp-endpoint.json")).unwrap()).unwrap();
        assert_eq!(
            crate::secret::unseal(endpoint["token"].as_str().unwrap()).unwrap(),
            "saved-secret"
        );
        // Clearing the legacy endpoint with an empty URL deletes its
        // file instead of writing an empty one.
        assert_eq!(save(root, "", "", false).unwrap().url, "");
        assert!(!root.join("mcp-endpoint.json").exists());
    }

    #[test]
    fn an_absent_legacy_file_is_already_cleared_but_other_removal_errors_surface() {
        let dir = tempfile::tempdir().unwrap();
        remove_legacy_endpoint(dir.path()).unwrap();
        fs::create_dir(dir.path().join("mcp-endpoint.json")).unwrap();
        assert!(remove_legacy_endpoint(dir.path()).is_err());
        // An invalid legacy path is not a corrupt named store that can be cleared.
        assert!(remove_server(dir.path(), "mcp").is_err());
    }

    #[test]
    fn a_matching_snapshot_replaces_only_the_authorization_header() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(".sealed-in-tests"), "").unwrap();
        let headers = BTreeMap::from([
            ("authorization".into(), "Basic fixture".into()),
            ("x-trace".into(), "keep".into()),
        ]);
        let entry = add_server(root, "files", "http://127.0.0.1:9/mcp", headers, None, true).unwrap();
        let expected = crate::mcp_store::CredentialSnapshot::of(&entry);
        let updated = set_server_api_key_if_snapshot_matches(root, "files", "fixture", &expected).unwrap().unwrap();
        assert!(updated.has_token());
        assert!(!updated.headers.contains_key("authorization"));
        assert_eq!(updated.headers["x-trace"], "keep");
        assert!(set_server_api_key_if_snapshot_matches(root, "files", "stale", &expected).unwrap().is_none());
    }

    #[test]
    fn set_api_key_drops_a_stored_authorization_header() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        let headers = BTreeMap::from([("authorization".to_owned(), "Basic basic-secret".to_owned())]);
        add_server(root, "keyed", "http://127.0.0.1:9/mcp", headers, None, true).unwrap();
        assert!(server(root, "keyed").unwrap().unwrap().headers.contains_key("authorization"));
        set_server_api_key(root, "keyed", "token-secret").unwrap();
        let entry = server(root, "keyed").unwrap().unwrap();
        assert!(!entry.headers.contains_key("authorization"), "the token is the sole credential now");
        assert_eq!(
            crate::secret::unseal(entry.token.as_deref().unwrap()).unwrap(),
            "token-secret"
        );
    }

    #[test]
    fn oauth_cas_set_server_api_key_only_when_url_matches() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        let headers = BTreeMap::from([
            ("authorization".into(), "Basic fixture".into()),
            ("x-trace".into(), "keep".into()),
        ]);
        add_server(root, "files", "http://127.0.0.1:9/mcp", headers, None, true).unwrap();
        // Matching URL snapshot: the credential is set (and sealed).
        let written = set_server_api_key_if_url_matches(root, "files", "tok-1", "http://127.0.0.1:9/mcp")
            .unwrap()
            .expect("matching URL writes");
        assert!(!written.headers.contains_key("authorization"));
        assert_eq!(written.headers["x-trace"], "keep");
        assert!(crate::secret::unseal(written.token.as_deref().unwrap()).unwrap() == "tok-1", "stored fixture credential did not match");
        // Mismatched snapshot: nothing is written, the old token survives.
        assert!(
            set_server_api_key_if_url_matches(root, "files", "tok-2", "http://127.0.0.1:1234/mcp")
                .unwrap()
                .is_none()
        );
        let entry = server(root, "files").unwrap().unwrap();
        assert!(crate::secret::unseal(entry.token.as_deref().unwrap()).unwrap() == "tok-1", "stored fixture credential did not match");
        // A substituted entry under the same name gets no token from the
        // old flow's snapshot, and a missing entry writes nothing.
        remove_server(root, "files").unwrap();
        add_server(root, "files", "http://127.0.0.1:1234/mcp", BTreeMap::new(), None, true).unwrap();
        assert!(
            set_server_api_key_if_url_matches(root, "files", "tok-3", "http://127.0.0.1:9/mcp")
                .unwrap()
                .is_none()
        );
        assert!(!server(root, "files").unwrap().unwrap().has_token());
        assert!(
            set_server_api_key_if_url_matches(root, "ghost", "tok-4", "http://127.0.0.1:9/mcp")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn save_with_a_fresh_key_drops_the_authorization_header_at_the_same_url() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        let headers = BTreeMap::from([
            ("authorization".to_owned(), "Basic basic-secret".to_owned()),
            ("x-api-key".to_owned(), "header-secret".to_owned()),
            ("x-trace".to_owned(), "on".to_owned()),
        ]);
        add_server(root, "mcp", "https://mcp.example/mcp", headers, None, true).unwrap();
        save(root, "https://mcp.example/mcp", "", false).unwrap();
        let unchanged = server(root, "mcp").unwrap().unwrap();
        assert_eq!(
            crate::secret::unseal(&unchanged.headers["authorization"]).unwrap(),
            "Basic basic-secret"
        );
        save(root, "https://mcp.example/mcp", "fresh-secret", false).unwrap();
        let entry = server(root, "mcp").unwrap().unwrap();
        assert_eq!(
            crate::secret::unseal(entry.token.as_deref().unwrap()).unwrap(),
            "fresh-secret"
        );
        assert!(
            !entry.headers.contains_key("authorization"),
            "a fresh key is the sole credential: no Authorization header beside the token"
        );
        // Distinct secret-header mechanisms survive, as token rotation does.
        assert_eq!(
            crate::secret::unseal(&entry.headers["x-api-key"]).unwrap(),
            "header-secret"
        );
        assert_eq!(entry.headers["x-trace"], "on");
    }

    #[test]
    fn add_server_with_a_token_drops_the_authorization_header() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        let headers = BTreeMap::from([
            ("authorization".to_owned(), "Basic basic-secret".to_owned()),
            ("x-trace".to_owned(), "on".to_owned()),
        ]);
        add_server(root, "keyed", "http://127.0.0.1:9/mcp", headers.clone(), Some("token-secret"), true).unwrap();
        let entry = server(root, "keyed").unwrap().unwrap();
        assert_eq!(
            crate::secret::unseal(entry.token.as_deref().unwrap()).unwrap(),
            "token-secret"
        );
        assert!(
            !entry.headers.contains_key("authorization"),
            "the engine layer drops the header when a token is present"
        );
        assert_eq!(entry.headers["x-trace"], "on");
        // Without a token the Authorization header is the credential and stays.
        add_server(root, "headeronly", "http://127.0.0.1:9/mcp", headers, None, true).unwrap();
        let entry = server(root, "headeronly").unwrap().unwrap();
        assert!(!entry.has_token());
        assert_eq!(
            crate::secret::unseal(&entry.headers["authorization"]).unwrap(),
            "Basic basic-secret"
        );
    }

    #[test]
    fn conditional_remove_only_removes_the_matched_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        add_server(root, "doomed", "https://mcp.example/mcp", BTreeMap::new(), Some("snap-secret"), true).unwrap();
        let snapshot = server(root, "doomed").unwrap().unwrap();
        // Mismatched URL or token: no-op, entry intact.
        assert!(!remove_server_matching(root, "doomed", "https://other.example/mcp", snapshot.token.as_deref()).unwrap());
        assert!(!remove_server_matching(root, "doomed", &snapshot.url, Some("sealed-other")).unwrap());
        assert!(server(root, "doomed").unwrap().is_some());
        // A concurrent replacement under the same name is preserved:
        // rolling back the stale snapshot must not delete it.
        assert!(remove_server(root, "doomed").unwrap());
        add_server(root, "doomed", "https://other.example/mcp", BTreeMap::new(), Some("replacement-secret"), true).unwrap();
        assert!(!remove_server_matching(root, "doomed", &snapshot.url, snapshot.token.as_deref()).unwrap());
        let replacement = server(root, "doomed").unwrap().unwrap();
        assert_eq!(replacement.url, "https://other.example/mcp");
        assert_eq!(
            crate::secret::unseal(replacement.token.as_deref().unwrap()).unwrap(),
            "replacement-secret"
        );
        // The exact snapshot match removes only that entry.
        assert!(remove_server_matching(root, "doomed", &replacement.url, replacement.token.as_deref()).unwrap());
        assert!(server(root, "doomed").unwrap().is_none());
        // On the now-empty store a conditional remove is a no-op false
        // and must not trigger the empty-store (tombstone) clear.
        assert!(crate::mcp_store::exists(root));
        assert!(!remove_server_matching(root, "doomed", "https://other.example/mcp", Some("anything")).unwrap());
        assert!(
            crate::mcp_store::exists(root),
            "conditional remove must not clear the tombstone"
        );
    }

    #[test]
    fn corrupt_store_repair_by_remove_is_restricted_to_the_default_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store = root.join("mcp-servers.json");
        fs::write(&store, "{broken").unwrap();
        // Any other name refuses with a clear error and leaves the
        // corrupt file untouched for the 'mcp' repair.
        let refused = remove_server(root, "files").unwrap_err();
        assert!(format!("{refused:#}").contains("mcp"), "{refused:#}");
        assert_eq!(fs::read_to_string(&store).unwrap(), "{broken");
        assert!(remove_server(root, "mcp").unwrap());
        assert!(!store.exists());
    }

    /// A server that only answers when both sealed headers arrive intact.
    async fn header_checked_tools() -> String {
        use axum::{Json, Router, http::HeaderMap, response::IntoResponse, routing::post};
        let route = post(|headers: HeaderMap, Json(msg): Json<serde_json::Value>| async move {
            let checked = headers.get("x-api-key").is_some_and(|value| value == "wire-secret")
                && headers.get("authorization").is_some_and(|value| value == "Basic basic-wire");
            if !checked {
                return axum::http::StatusCode::UNAUTHORIZED.into_response();
            }
            let reply = |result: serde_json::Value| {
                Json(serde_json::json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response()
            };
            match msg["method"].as_str().unwrap_or_default() {
                "initialize" => reply(serde_json::json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})),
                "tools/list" => {
                    let tools = ["read_file", "write_file", "delete_file"]
                        .map(|name| serde_json::json!({"name":name,"inputSchema":{"type":"object"}}));
                    reply(serde_json::json!({ "tools": tools }))
                }
                _ => axum::http::StatusCode::ACCEPTED.into_response(),
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
        url
    }

    #[tokio::test]
    async fn secret_headers_round_trip_to_the_wire() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        let url = header_checked_tools().await;
        let headers = BTreeMap::from([
            ("x-api-key".to_owned(), "wire-secret".to_owned()),
            ("authorization".to_owned(), "Basic basic-wire".to_owned()),
        ]);
        add_server(root, "wire", &url, headers, None, true).unwrap();
        let text = fs::read_to_string(root.join("mcp-servers.json")).unwrap();
        assert!(!text.contains("wire-secret"), "{text}");
        assert!(!text.contains("basic-wire"), "{text}");
        assert_eq!(probe_named(root, "wire").await.unwrap().len(), 3);
    }

    /// A server that only answers when a plain header carrying a
    /// sealed-looking value arrived byte-identical.
    async fn plain_header_checked_tools() -> String {
        use axum::{Json, Router, http::HeaderMap, response::IntoResponse, routing::post};
        let route = post(|headers: HeaderMap, Json(msg): Json<serde_json::Value>| async move {
            if !headers.get("x-trace").is_some_and(|value| value == "mercury-sealed:1:AAAA") {
                return axum::http::StatusCode::UNAUTHORIZED.into_response();
            }
            let reply = |result: serde_json::Value| {
                Json(serde_json::json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response()
            };
            match msg["method"].as_str().unwrap_or_default() {
                "initialize" => reply(serde_json::json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})),
                "tools/list" => {
                    let tools = ["read_file", "write_file", "delete_file"]
                        .map(|name| serde_json::json!({"name":name,"inputSchema":{"type":"object"}}));
                    reply(serde_json::json!({ "tools": tools }))
                }
                _ => axum::http::StatusCode::ACCEPTED.into_response(),
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
        url
    }

    #[tokio::test]
    async fn plain_sealed_looking_headers_pass_verbatim_to_the_wire() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        let url = plain_header_checked_tools().await;
        // x-trace is not secret-named: its sealed-looking value is stored
        // and presented verbatim, never fed to the unsealer at connect.
        let headers = BTreeMap::from([("x-trace".to_owned(), "mercury-sealed:1:AAAA".to_owned())]);
        add_server(root, "plain", &url, headers, None, true).unwrap();
        assert_eq!(probe_named(root, "plain").await.unwrap().len(), 3);
    }

    /// A server that only answers when the mixed-template secret header
    /// arrived unsealed and expanded.
    async fn mixed_header_checked_tools() -> String {
        use axum::{Json, Router, http::HeaderMap, response::IntoResponse, routing::post};
        let route = post(|headers: HeaderMap, Json(msg): Json<serde_json::Value>| async move {
            if !headers.get("x-auth-token").is_some_and(|value| value == "Bearer wire") {
                return axum::http::StatusCode::UNAUTHORIZED.into_response();
            }
            let reply = |result: serde_json::Value| {
                Json(serde_json::json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response()
            };
            match msg["method"].as_str().unwrap_or_default() {
                "initialize" => reply(serde_json::json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})),
                "tools/list" => {
                    let tools = ["read_file", "write_file", "delete_file"]
                        .map(|name| serde_json::json!({"name":name,"inputSchema":{"type":"object"}}));
                    reply(serde_json::json!({ "tools": tools }))
                }
                _ => axum::http::StatusCode::ACCEPTED.into_response(),
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
        url
    }

    #[tokio::test]
    async fn mixed_template_secret_headers_unseal_then_expand_at_connect() {
        const CHILD: &str = "MERCURY_TEST_HEADER_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "connector::tests::mixed_template_secret_headers_unseal_then_expand_at_connect"])
                .env(CHILD, "1")
                .env("MERCURY_TEST_MIXED_SUFFIX", "wire")
                .env("MERCURY-INVALID", "never expand")
                .status().unwrap();
            assert!(status.success());
            return;
        }
        assert_eq!(expand_header("${MERCURY-INVALID} ${MERCURY_TEST_MIXED_SUFFIX}"), "${MERCURY-INVALID} wire");
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        let url = mixed_header_checked_tools().await;
        let headers = BTreeMap::from([("x-auth-token".to_owned(), "Bearer ${MERCURY_TEST_MIXED_SUFFIX}".to_owned())]);
        add_server(root, "mixedwire", &url, headers, None, true).unwrap();
        let text = fs::read_to_string(root.join("mcp-servers.json")).unwrap();
        assert!(!text.contains("MERCURY_TEST_MIXED_SUFFIX"), "{text}");
        assert_eq!(probe_named(root, "mixedwire").await.unwrap().len(), 3);
    }

    #[test]
    fn environment_token_is_never_persisted_and_rotation_is_seen() {
        const CHILD: &str = "MERCURY_TEST_MCP_ENV_TOKEN_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            fs::write(root.join(".sealed-in-tests"), "").unwrap();
            // No file and no store: the environment endpoint is env-sourced.
            let initial = servers(root).unwrap();
            assert_eq!(initial.len(), 1);
            assert!(initial[0].env_token);
            assert_eq!(initial[0].token.as_deref(), Some("env-token-one"));
            assert!(summary(root).unwrap().has_token);
            // Migrating through an unrelated add must not copy the env
            // token into the store file.
            add_server(root, "other", "http://127.0.0.1:9/mcp", BTreeMap::new(), None, true).unwrap();
            let text = fs::read_to_string(root.join("mcp-servers.json")).unwrap();
            assert!(!text.contains("env-token-one"), "{text}");
            let stored = crate::mcp_store::read(root).unwrap();
            let stored_default = stored.iter().find(|server| server.name == "mcp").unwrap();
            assert!(stored_default.env_token);
            assert_eq!(stored_default.token, None);
            // Rotation is seen without any disk write. This child process
            // runs only this test, so no concurrent reader can race it.
            unsafe { std::env::set_var("MERCURY_MCP_TOKEN", "env-token-two") };
            let rotated = server(root, "mcp").unwrap().unwrap();
            assert_eq!(rotated.token.as_deref(), Some("env-token-two"));
            assert!(summary(root).unwrap().has_token);
            let text = fs::read_to_string(root.join("mcp-servers.json")).unwrap();
            assert!(!text.contains("env-token-two"), "{text}");
            // An explicit key takes the entry off environment sourcing.
            set_server_api_key(root, "mcp", "explicit-secret").unwrap();
            let explicit = server(root, "mcp").unwrap().unwrap();
            assert!(!explicit.env_token);
            assert_eq!(
                crate::secret::unseal(explicit.token.as_deref().unwrap()).unwrap(),
                "explicit-secret"
            );
            let text = fs::read_to_string(root.join("mcp-servers.json")).unwrap();
            assert!(!text.contains("explicit-secret"), "{text}");
            // Emptying the store writes it empty: the environment
            // fallback does not resurrect.
            assert!(remove_server(root, "other").unwrap());
            assert!(remove_server(root, "mcp").unwrap());
            assert!(crate::mcp_store::exists(root));
            assert!(server(root, "mcp").unwrap().is_none());
            // Only the same-name retry clears the tombstone left by
            // "mcp" (the removal that emptied the store); "other" is a
            // ghost here and must leave it intact.
            assert!(!remove_server(root, "other").unwrap());
            assert!(crate::mcp_store::exists(root));
            assert!(remove_server(root, "mcp").unwrap());
            assert!(!crate::mcp_store::exists(root));
            let resumed = server(root, "mcp").unwrap().unwrap();
            assert!(resumed.env_token);
            assert_eq!(resumed.token.as_deref(), Some("env-token-two"));
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "connector::tests::environment_token_is_never_persisted_and_rotation_is_seen"])
            .env(CHILD, "1")
            .env("MERCURY_MCP_URL", "http://127.0.0.1:4321/mcp")
            .env("MERCURY_MCP_TOKEN", "env-token-one")
            .env_remove("HERMES_RUST_MCP_URL")
            .env_remove("HERMES_RUST_MCP_TOKEN")
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr),
        );
    }

    #[test]
    fn a_pinned_environment_token_is_normalized_back_to_env_sourced() {
        const CHILD: &str = "MERCURY_TEST_MCP_PINNED_TOKEN_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            fs::write(root.join(".sealed-in-tests"), "").unwrap();
            // Simulate the a844 shape by hand (a mutate would already
            // normalize it): an ordinary sealed token, no env_token flag,
            // whose plaintext equals the current MERCURY_MCP_TOKEN.
            let sealed = crate::secret::seal(root, "pinned-secret").unwrap();
            fs::write(
                root.join("mcp-servers.json"),
                serde_json::json!({"servers":[{"name":"mcp","url":"https://mcp.example/mcp","token":sealed}]}).to_string(),
            )
            .unwrap();
            let loaded = server(root, "mcp").unwrap().unwrap();
            assert!(loaded.env_token, "a token unsealing to the env value loads env-sourced");
            assert_eq!(loaded.token.as_deref(), Some("pinned-secret"));
            // The next mutation persists the normalized shape: no token
            // copy on disk, rotation tracked from then on.
            add_server(root, "other", "http://127.0.0.1:9/mcp", BTreeMap::new(), None, true).unwrap();
            let stored = crate::mcp_store::read(root).unwrap();
            let stored_default = stored.iter().find(|server| server.name == "mcp").unwrap();
            assert!(stored_default.env_token);
            assert_eq!(stored_default.token, None);
            unsafe { std::env::set_var("MERCURY_MCP_TOKEN", "pinned-rotated") };
            let rotated = server(root, "mcp").unwrap().unwrap();
            assert_eq!(rotated.token.as_deref(), Some("pinned-rotated"));
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "connector::tests::a_pinned_environment_token_is_normalized_back_to_env_sourced"])
            .env(CHILD, "1")
            .env("MERCURY_MCP_TOKEN", "pinned-secret")
            .env_remove("HERMES_RUST_MCP_TOKEN")
            .env_remove("MERCURY_MCP_URL")
            .env_remove("HERMES_RUST_MCP_URL")
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr),
        );
    }

    #[tokio::test]
    async fn probe_lists_the_servers_tools() {
        let dir = tempfile::tempdir().unwrap();
        let url = three_tools().await;
        save(dir.path(), &url, "", false).unwrap();
        let tools = probe(dir.path()).await.unwrap();
        assert_eq!(tools.len(), 3);
        let names: Vec<&str> = tools.iter().filter_map(|tool| tool["name"].as_str()).collect();
        for expected in ["read_file", "write_file", "delete_file"] {
            assert!(names.contains(&expected), "{names:?}");
        }
        assert!(tools.iter().all(|tool| tool["description"] == "External MCP tool"));
        let schema_chars = serde_json::to_string(&serde_json::json!({"type": "object"})).unwrap().len() as u64;
        assert!(tools.iter().all(|tool| tool["schema_chars"].as_u64() == Some(schema_chars)));
    }

    #[tokio::test]
    async fn probe_without_a_configured_server_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert!(probe(dir.path()).await.is_err());
    }

    async fn scoped_tools() -> (String, std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>) {
        use axum::{Json, Router, http::HeaderMap, response::IntoResponse, routing::post};
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let route = post(move |headers: HeaderMap, Json(msg): Json<serde_json::Value>| {
            let recorded = recorded.clone();
            async move {
                let token = headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.strip_prefix("Bearer "))
                    .unwrap_or_default()
                    .to_owned();
                let reply = |result: serde_json::Value| {
                    Json(serde_json::json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response()
                };
                match msg["method"].as_str().unwrap_or_default() {
                    "initialize" => reply(serde_json::json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})),
                    "tools/list" => {
                        let tools: Vec<&str> = match token.rsplit_once('-') {
                            Some((_, "read")) => vec!["read_file"],
                            Some((_, "write")) => vec!["read_file", "write_file"],
                            Some((_, "delete")) => vec!["read_file", "delete_file"],
                            _ => Vec::new(),
                        };
                        let tools: Vec<_> = tools.into_iter()
                            .map(|name| serde_json::json!({"name":name,"inputSchema":{"type":"object"}}))
                            .collect();
                        reply(serde_json::json!({"tools": tools}))
                    }
                    "tools/call" => {
                        let name = msg["params"]["name"].as_str().unwrap_or_default().to_owned();
                        recorded.lock().unwrap().push((token.clone(), name.clone()));
                        reply(serde_json::json!({"content":[{"type":"text","text":format!("{name} via {token}")}]}))
                    }
                    _ => axum::http::StatusCode::ACCEPTED.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
        (url, calls)
    }

    async fn connected_one(root: &Path) -> crate::mcp::Mcp {
        let (mut servers, failed) = connect_all(root).await.unwrap();
        assert!(!failed && servers.len() == 1, "one connector expected");
        servers.remove(0)
    }

    #[tokio::test]
    async fn two_profiles_keep_connector_account_grants_switching_and_revocation_apart() {
        let (url, calls) = scoped_tools().await;
        let profile_a = tempfile::tempdir().unwrap();
        let profile_b = tempfile::tempdir().unwrap();
        for (root, token) in [(profile_a.path(), "alpha-read"), (profile_b.path(), "beta-write")] {
            add_server(root, "files", &url, BTreeMap::new(), Some(token), true).unwrap();
        }
        let canonical = validated(&url).unwrap().to_string();

        let mut alpha = connected_one(profile_a.path()).await;
        assert!(alpha.contains("files__read_file") && !alpha.contains("files__write_file"));
        for alternate in ["files__write_file ", " files__write_file", "FILES__write_file", "files__write_file\u{200b}"] {
            assert!(alpha.call(alternate, &serde_json::json!({})).await.is_err(), "{alternate:?}");
        }
        let reply = alpha.call("files__read_file", &serde_json::json!({})).await.unwrap();
        assert!(reply["content"][0]["text"].as_str().unwrap().contains("read_file via alpha-read"));
        assert_eq!(*calls.lock().unwrap(), [("alpha-read".into(), "read_file".into())]);

        let mut beta = connected_one(profile_b.path()).await;
        assert!(beta.contains("files__write_file"));
        let reply = beta.call("files__write_file", &serde_json::json!({})).await.unwrap();
        assert!(reply["content"][0]["text"].as_str().unwrap().contains("write_file via beta-write"));
        assert_eq!(calls.lock().unwrap().last().cloned(), Some(("beta-write".into(), "write_file".into())));

        // Switch profile A to its write grant: the old connection retires and the next uses the new account.
        let rotated = set_server_api_key(profile_a.path(), "files", "alpha-write").unwrap();
        assert!(!alpha.current(profile_a.path(), &crate::settings::ProfileSettings::load(profile_a.path()).unwrap()));
        alpha.close().await;
        let mut alpha = connect_entry(profile_a.path(), &rotated).await.unwrap().unwrap();
        let reply = alpha.call("files__write_file", &serde_json::json!({})).await.unwrap();
        assert!(reply["content"][0]["text"].as_str().unwrap().contains("write_file via alpha-write"));

        // Disable the write tool in profile A only. Its schemas drop the tool, and direct calls are refused
        // before the server sees them, including respelled names; the read tool remains usable.
        let filter = crate::settings::McpToolFilter { include: None, exclude: vec!["write_file".into()] };
        crate::settings::ProfileSettings::set_mcp_server_tools(profile_a.path(), &canonical, filter).unwrap();
        assert!(!alpha.current(profile_a.path(), &crate::settings::ProfileSettings::load(profile_a.path()).unwrap()));
        alpha.close().await;
        let mut alpha = connected_one(profile_a.path()).await;
        assert!(alpha.contains("files__read_file") && !alpha.contains("files__write_file"));
        let before = calls.lock().unwrap().len();
        for name in ["files__write_file", "files__write_*", "files__write_file ", "mcp__write_file"] {
            assert!(alpha.call(name, &serde_json::json!({})).await.is_err(), "{name}");
        }
        assert_eq!(calls.lock().unwrap().len(), before, "a refused direct call never reached the server");
        alpha.call("files__read_file", &serde_json::json!({})).await.unwrap();
        assert_eq!(calls.lock().unwrap()[before], ("alpha-write".into(), "read_file".into()));

        // Profile B keeps the same app enabled and its own account.
        beta.close().await;
        let mut beta = connected_one(profile_b.path()).await;
        assert!(beta.contains("files__write_file"));
        beta.call("files__write_file", &serde_json::json!({})).await.unwrap();
        assert_eq!(calls.lock().unwrap().last().cloned(), Some(("beta-write".into(), "write_file".into())));
        beta.close().await;

        // Revoke profile A's account: the connector is gone there and the old connection retires.
        assert!(remove_server(profile_a.path(), "files").unwrap());
        assert!(!alpha.current(profile_a.path(), &crate::settings::ProfileSettings::load(profile_a.path()).unwrap()));
        assert!(connect_all(profile_a.path()).await.unwrap().0.is_empty());
        assert!(probe_named(profile_a.path(), "files").await.is_err());
        let mut beta = connected_one(profile_b.path()).await;
        beta.call("files__write_file", &serde_json::json!({})).await.unwrap();
        assert_eq!(calls.lock().unwrap().last().cloned(), Some(("beta-write".into(), "write_file".into())));
        beta.close().await;
        alpha.close().await;
    }


    #[tokio::test]
    async fn one_shared_connector_tool_can_be_disabled_for_one_profile_only() {
        let (url, calls) = scoped_tools().await;
        let profile_a = tempfile::tempdir().unwrap();
        let profile_b = tempfile::tempdir().unwrap();
        for root in [profile_a.path(), profile_b.path()] {
            add_server(root, "files", &url, BTreeMap::new(), Some("shared-write"), true).unwrap();
        }
        let canonical = validated(&url).unwrap().to_string();
        crate::settings::ProfileSettings::set_mcp_server_tools(
            profile_a.path(),
            &canonical,
            crate::settings::McpToolFilter { include: None, exclude: vec!["write_file".into()] },
        )
        .unwrap();
        let mut a = connected_one(profile_a.path()).await;
        assert!(a.contains("files__read_file") && !a.contains("files__write_file"));
        assert!(a.specs().iter().all(|spec| spec["function"]["name"] != "files__write_file"));
        let before = calls.lock().unwrap().len();
        for alternate in ["files__write_file", " files__write_file", "files__write_file ", "FILES__write_file"] {
            assert!(a.call(alternate, &serde_json::json!({})).await.is_err(), "{alternate:?}");
        }
        assert_eq!(calls.lock().unwrap().len(), before, "no refused spelling reached the connector");
        a.call("files__read_file", &serde_json::json!({})).await.unwrap();
        a.close().await;

        let mut b = connected_one(profile_b.path()).await;
        assert!(b.contains("files__write_file"));
        b.call("files__write_file", &serde_json::json!({})).await.unwrap();
        assert_eq!(calls.lock().unwrap().last().cloned(), Some(("shared-write".into(), "write_file".into())));
        b.close().await;
    }


    #[tokio::test]
    async fn one_shared_account_can_be_turned_off_for_one_profile_only() {
        let (url, calls) = scoped_tools().await;
        let profile_a = tempfile::tempdir().unwrap();
        let profile_b = tempfile::tempdir().unwrap();
        for root in [profile_a.path(), profile_b.path()] {
            save(root, &url, "shared-write", false).unwrap();
        }
        let disabled = serde_json::json!({"mcp_tools": false});
        crate::settings::ProfileSettings::update(profile_a.path(), disabled.as_object().unwrap()).unwrap();
        let a_settings = crate::settings::ProfileSettings::load(profile_a.path()).unwrap();
        assert!(!a_settings.connect_profile_mcp(), "the connector is off in profile A");
        let (mut servers, failed) = connect_all(profile_a.path()).await.unwrap();
        assert!(!failed && servers.len() == 1);
        let mut a = servers.remove(0);
        assert!(!a.current(profile_a.path(), &a_settings), "the disabled connector is unauthorized in profile A");
        a.close().await;

        let b_settings = crate::settings::ProfileSettings::load(profile_b.path()).unwrap();
        assert!(b_settings.connect_profile_mcp());
        let (mut servers, failed) = connect_all(profile_b.path()).await.unwrap();
        assert!(!failed && servers.len() == 1);
        let mut b = servers.remove(0);
        assert!(b.current(profile_b.path(), &b_settings));
        assert!(b.contains("mcp__read_file") && b.contains("mcp__write_file"));
        b.call("mcp__write_file", &serde_json::json!({})).await.unwrap();
        assert_eq!(calls.lock().unwrap().last().cloned(), Some(("shared-write".into(), "write_file".into())));
        b.close().await;
    }
}
