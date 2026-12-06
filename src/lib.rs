//! Database translation overrides on top of JSON lang files for Laravel for Rust.
//!
//! Laravel for Rust has no translator to hook into, so the package is the translator: it reads
//! `lang/<locale>.json` and `lang/<locale>/<group>.json` (plus package namespaces), and a
//! non-empty override in the `translation_lines` table wins over the file. [`scan`] copies the
//! files into the table so an admin UI can list and edit every line, [`export`] writes the
//! overrides back into the files.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, RwLock};

use laravel::config::{Config, Env};
use laravel::console::clap;
use laravel::container::Registrar;
use laravel::db::Json;
use laravel::foundation::ServiceProvider;
use laravel::model::{Changes, Draft, Hooks, create, model, update};
use laravel::time::{Timestamp, ToSpan};
use serde_json::{Map, Value};

/// `locale => value`.
pub type Texts = BTreeMap<String, String>;
/// `locale => key => value`.
pub type Lines = BTreeMap<String, BTreeMap<String, String>>;

/// Package config, read from `TRANSLATION_MANAGER_*` env vars.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslationManagerConfig {
    /// `TRANSLATION_MANAGER_LANG_PATH`, default `lang`.
    pub lang_path: PathBuf,
    /// `TRANSLATION_MANAGER_LOCALES` (comma separated). Empty = the locales found in `lang_path`.
    pub locales: Vec<String>,
    /// `APP_FALLBACK_LOCALE`, default `en`: used when the asked locale has no line.
    pub fallback_locale: String,
    /// `TRANSLATION_MANAGER_CACHE_STORE`, default the app's default store.
    pub cache_store: Option<String>,
    /// Package namespaces (`billing::invoices.title`) => their lang directory. Set with
    /// [`TranslationManagerServiceProvider::namespace`]. Directories under
    /// `lang/vendor/<namespace>` are namespaces too, and override the package's files.
    pub namespaces: BTreeMap<String, PathBuf>,
}

impl Default for TranslationManagerConfig {
    fn default() -> Self {
        Self {
            lang_path: "lang".into(),
            locales: vec![],
            fallback_locale: "en".into(),
            cache_store: None,
            namespaces: BTreeMap::new(),
        }
    }
}

fn settings() -> TranslationManagerConfig {
    laravel::config::config()
        .section::<TranslationManagerConfig>()
        .clone()
}

/// One translation key: its file values (`source`) and its overrides (`text`), per locale.
/// `namespace` and `group` are `*` for the JSON files.
#[model(hooks)]
pub struct TranslationLine {
    pub id: i64,
    #[default]
    pub namespace: String,
    pub group: String,
    pub key: String,
    pub source: Option<Json<Texts>>,
    pub text: Option<Json<Texts>>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// Blank overrides are dropped; no override at all is `NULL`.
fn normalized(text: Option<&Json<Texts>>) -> Option<Json<Texts>> {
    let texts: Texts = text?
        .0
        .iter()
        .filter(|(_, value)| !value.trim().is_empty())
        .map(|(locale, value)| (locale.clone(), value.clone()))
        .collect();
    (!texts.is_empty()).then_some(Json(texts))
}

impl Hooks for TranslationLine {
    async fn creating(draft: &mut Draft<Self>) -> laravel::Result<()> {
        let text = normalized(draft.get(Self::text).and_then(Option::as_ref));
        draft.set(Self::text, text);
        if let (Some(namespace), Some(group)) = (draft.get(Self::namespace), draft.get(Self::group))
        {
            flush(namespace, group).await?;
        }
        Ok(())
    }

    async fn updating(&mut self, _changes: &Changes<Self>) -> laravel::Result<()> {
        self.text = normalized(self.text.as_ref());
        flush(&self.namespace, &self.group).await
    }

    async fn deleting(&self) -> laravel::Result<()> {
        flush(&self.namespace, &self.group).await
    }
}

impl TranslationLine {
    /// The override for `locale`, else the file value.
    #[must_use]
    pub fn value(&self, locale: &str) -> Option<&str> {
        fn pick<'a>(texts: Option<&'a Json<Texts>>, locale: &str) -> Option<&'a str> {
            texts
                .and_then(|json| json.0.get(locale))
                .filter(|value| !value.trim().is_empty())
                .map(String::as_str)
        }
        pick(self.text.as_ref(), locale).or_else(|| pick(self.source.as_ref(), locale))
    }

    /// `billing::invoices.title`, `auth.failed` or the JSON key itself.
    #[must_use]
    pub fn full_key(&self) -> String {
        let key = if self.group == "*" {
            self.key.clone()
        } else {
            format!("{}.{}", self.group, self.key)
        };
        if self.namespace == "*" {
            key
        } else {
            format!("{}::{key}", self.namespace)
        }
    }

    /// Set (or, with a blank `value`, remove) the override for `locale`.
    ///
    /// # Errors
    ///
    /// When the update or the cache flush fails.
    pub async fn set_text(&mut self, locale: &str, value: &str) -> laravel::Result<()> {
        let mut texts = self.text.clone().map(|json| json.0).unwrap_or_default();
        texts.insert(locale.to_owned(), value.to_owned());
        let this = &mut *self;
        update!(this {
            text: Some(Json(texts))
        })
        .await?;
        // The hook flushed before the write; flush again so no reader cached the old row.
        flush(&self.namespace, &self.group).await
    }

    /// Lines with neither an override nor a file value for `locale`.
    ///
    /// # Errors
    ///
    /// When the query fails.
    pub async fn missing(locale: &str) -> laravel::Result<Vec<Self>> {
        // ponytail: filtered in Rust, JSON path queries differ per database.
        let lines = Self::query().get().await?;
        Ok(lines
            .into_iter()
            .filter(|line| line.value(locale).is_none())
            .collect())
    }
}

fn cache() -> laravel::Result<laravel::cache::Repository> {
    let manager = laravel::cache::manager();
    match settings().cache_store {
        Some(store) => manager.store(&store),
        None => manager.default_store(),
    }
}

fn cache_key(namespace: &str, group: &str) -> String {
    format!("translation-manager:{namespace}:{group}")
}

/// Forget the cached overrides of a group.
///
/// # Errors
///
/// When the cache store fails.
pub async fn flush(namespace: &str, group: &str) -> laravel::Result<()> {
    cache()?.forget(&cache_key(namespace, group)).await?;
    Ok(())
}

/// The database overrides of a group, cached until a line of the group changes.
///
/// # Errors
///
/// When the cache or the query fails.
pub async fn overrides(namespace: &str, group: &str) -> laravel::Result<Lines> {
    let (namespace, group) = (namespace.to_owned(), group.to_owned());
    cache()?
        .remember(&cache_key(&namespace, &group), 30.days(), || async move {
            let rows = TranslationLine::query()
                .filter(
                    TranslationLine::namespace.eq(namespace)
                        & TranslationLine::group.eq(group)
                        & TranslationLine::text.is_not_null(),
                )
                .get()
                .await?;
            let mut lines = Lines::new();
            for row in rows {
                for (locale, value) in row.text.map(|json| json.0).unwrap_or_default() {
                    if !value.trim().is_empty() {
                        lines
                            .entry(locale)
                            .or_default()
                            .insert(row.key.clone(), value);
                    }
                }
            }
            Ok(lines)
        })
        .await
}

// ponytail: lang files are read once per process; restart (or `export`) after editing them by hand.
type FileCache = HashMap<PathBuf, Arc<BTreeMap<String, String>>>;
static FILES: LazyLock<RwLock<FileCache>> = LazyLock::new(RwLock::default);

/// A JSON lang file, nested objects flattened to dotted keys. Missing or invalid = empty.
fn read_file(path: &Path, flatten: bool) -> BTreeMap<String, String> {
    let Ok(json) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&json) else {
        return BTreeMap::new();
    };
    let mut lines = BTreeMap::new();
    collect(&object, "", flatten, &mut lines);
    lines
}

fn collect(
    object: &Map<String, Value>,
    prefix: &str,
    flatten: bool,
    out: &mut BTreeMap<String, String>,
) {
    for (key, value) in object {
        let key = format!("{prefix}{key}");
        match value {
            Value::String(text) => {
                out.insert(key, text.clone());
            }
            Value::Object(child) if flatten => collect(child, &format!("{key}."), flatten, out),
            _ => {}
        }
    }
}

fn cached_file(path: PathBuf, flatten: bool) -> Arc<BTreeMap<String, String>> {
    if let Some(lines) = FILES
        .read()
        .ok()
        .and_then(|files| files.get(&path).cloned())
    {
        return lines;
    }
    let lines = Arc::new(read_file(&path, flatten));
    if let Ok(mut files) = FILES.write() {
        files.insert(path, Arc::clone(&lines));
    }
    lines
}

/// The files of a group for `locale`, in load order (later wins).
fn files_of(
    config: &TranslationManagerConfig,
    namespace: &str,
    group: &str,
    locale: &str,
) -> Vec<(PathBuf, bool)> {
    let lang = &config.lang_path;
    match (namespace, group) {
        ("*", "*") => vec![(lang.join(format!("{locale}.json")), false)],
        ("*", group) => vec![(lang.join(locale).join(format!("{group}.json")), true)],
        (namespace, group) => {
            let mut files = vec![];
            if let Some(hint) = config.namespaces.get(namespace) {
                files.push((hint.join(locale).join(format!("{group}.json")), true));
            }
            let vendor = lang.join("vendor").join(namespace).join(locale);
            files.push((vendor.join(format!("{group}.json")), true));
            files
        }
    }
}

fn file_lines(
    config: &TranslationManagerConfig,
    namespace: &str,
    group: &str,
    locale: &str,
    fresh: bool,
) -> BTreeMap<String, String> {
    let mut lines = BTreeMap::new();
    for (path, flatten) in files_of(config, namespace, group, locale) {
        if fresh {
            lines.extend(read_file(&path, flatten));
        } else {
            lines.extend(
                cached_file(path, flatten)
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
        }
    }
    lines
}

async fn lookup(
    config: &TranslationManagerConfig,
    locale: &str,
    namespace: &str,
    group: &str,
    key: &str,
) -> laravel::Result<Option<String>> {
    if let Some(value) = overrides(namespace, group)
        .await?
        .get(locale)
        .and_then(|lines| lines.get(key))
    {
        return Ok(Some(value.clone()));
    }
    Ok(file_lines(config, namespace, group, locale, false)
        .get(key)
        .cloned())
}

/// The line for `key` in `locale`, else in the fallback locale. `key` is a JSON key
/// (`"Welcome back"`), `group.key` (`auth.failed`) or `namespace::group.key`.
///
/// # Errors
///
/// When the cache or the database fails.
pub async fn get(locale: &str, key: &str) -> laravel::Result<Option<String>> {
    let config = settings();
    let (namespace, rest) = key.split_once("::").unwrap_or(("*", key));
    let mut locales = vec![locale];
    if config.fallback_locale != locale {
        locales.push(&config.fallback_locale);
    }
    for locale in locales {
        if namespace == "*"
            && let Some(value) = lookup(&config, locale, "*", "*", rest).await?
        {
            return Ok(Some(value));
        }
        if let Some((group, item)) = rest.split_once('.')
            && let Some(value) = lookup(&config, locale, namespace, group, item).await?
        {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

/// [`get`] with `:name` placeholders replaced; the key itself when there's no line.
///
/// # Errors
///
/// When the cache or the database fails.
pub async fn trans(locale: &str, key: &str, replace: &[(&str, &str)]) -> laravel::Result<String> {
    let mut line = get(locale, key).await?.unwrap_or_else(|| key.to_owned());
    // Longest names first, so `:name` doesn't eat `:names`.
    let mut replace = replace.to_vec();
    replace.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
    for (name, value) in replace {
        line = line.replace(&format!(":{name}"), value);
    }
    Ok(line)
}

/// The configured locales, else the fallback locale plus every locale directory and
/// `<locale>.json` in `lang_path`, sorted.
#[must_use]
pub fn locales() -> Vec<String> {
    let config = settings();
    if !config.locales.is_empty() {
        return config.locales;
    }
    let mut found = BTreeSet::from([config.fallback_locale]);
    for entry in std::fs::read_dir(&config.lang_path)
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_owned();
        let is_json = path.extension().is_some_and(|ext| ext == "json");
        if (path.is_dir() && name != "vendor") || is_json {
            found.insert(name);
        }
    }
    found
        .into_iter()
        .filter(|locale| !locale.is_empty())
        .collect()
}

/// The `group` names (`auth`, `admin/users`) of the JSON files under `<root>/<locale>/`.
fn groups_in(root: &Path) -> BTreeSet<String> {
    fn walk(dir: &Path, base: &Path, out: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, base, out);
            } else if path.extension().is_some_and(|ext| ext == "json")
                && let Ok(relative) = path.with_extension("").strip_prefix(base)
            {
                out.insert(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut groups = BTreeSet::new();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() && entry.file_name() != "vendor" {
            walk(&path, &path, &mut groups);
        }
    }
    groups
}

fn groups(config: &TranslationManagerConfig) -> BTreeSet<(String, String)> {
    let star = || "*".to_owned();
    let mut groups = BTreeSet::from([(star(), star())]);
    groups.extend(
        groups_in(&config.lang_path)
            .into_iter()
            .map(|group| (star(), group)),
    );
    let vendor = config.lang_path.join("vendor");
    let mut namespaces: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for (namespace, hint) in &config.namespaces {
        namespaces
            .entry(namespace.clone())
            .or_default()
            .push(hint.clone());
    }
    for entry in std::fs::read_dir(&vendor).into_iter().flatten().flatten() {
        if entry.path().is_dir() {
            let namespace = entry.file_name().to_string_lossy().into_owned();
            namespaces.entry(namespace).or_default().push(entry.path());
        }
    }
    for (namespace, roots) in namespaces {
        for root in roots {
            groups.extend(
                groups_in(&root)
                    .into_iter()
                    .map(|group| (namespace.clone(), group)),
            );
        }
    }
    groups
}

/// Longest key the table holds.
pub const MAX_KEY_LENGTH: usize = 500;

/// Copy every lang file line into `translation_lines` (`source`), keeping the overrides.
/// Returns how many lines there are.
///
/// # Errors
///
/// When the database fails.
pub async fn scan() -> laravel::Result<usize> {
    let config = settings();
    let locales = locales();
    let mut found: BTreeMap<(String, String, String), Texts> = BTreeMap::new();
    for (namespace, group) in groups(&config) {
        for locale in &locales {
            for (key, value) in file_lines(&config, &namespace, &group, locale, true) {
                if key.chars().count() <= MAX_KEY_LENGTH {
                    found
                        .entry((namespace.clone(), group.clone(), key))
                        .or_default()
                        .insert(locale.clone(), value);
                }
            }
        }
    }

    // ponytail: loads the table once and writes row by row; batch upserts if scans get slow.
    let mut existing: HashMap<(String, String, String), TranslationLine> = TranslationLine::query()
        .get()
        .await?
        .into_iter()
        .map(|line| {
            (
                (line.namespace.clone(), line.group.clone(), line.key.clone()),
                line,
            )
        })
        .collect();
    let count = found.len();
    for ((namespace, group, key), texts) in found {
        match existing.remove(&(namespace.clone(), group.clone(), key.clone())) {
            Some(mut line) => {
                if line.source.as_ref().map(|json| &json.0) != Some(&texts) {
                    update!(line {
                        source: Some(Json(texts))
                    })
                    .await?;
                }
            }
            None => {
                create!(TranslationLine {
                    namespace,
                    group,
                    key,
                    source: Some(Json(texts)),
                })
                .await?;
            }
        }
    }
    Ok(count)
}

/// Write the overrides into the lang files (only `locales`, or all when empty) and return the
/// files written. `clear` then removes the exported overrides from the table.
///
/// # Errors
///
/// When the database or a file write fails.
pub async fn export(locales: &[String], clear: bool) -> laravel::Result<Vec<PathBuf>> {
    let config = settings();
    let lines = TranslationLine::query()
        .filter(TranslationLine::text.is_not_null())
        .get()
        .await?;
    let mut by_file: BTreeMap<(String, String, String), BTreeMap<String, String>> = BTreeMap::new();
    for line in &lines {
        for (locale, value) in line.text.as_ref().map(|json| &json.0).into_iter().flatten() {
            if !value.trim().is_empty() && (locales.is_empty() || locales.contains(locale)) {
                by_file
                    .entry((line.namespace.clone(), line.group.clone(), locale.clone()))
                    .or_default()
                    .insert(line.key.clone(), value.clone());
            }
        }
    }

    let mut written = vec![];
    for ((namespace, group, locale), values) in by_file {
        let path = match files_of(&config, &namespace, &group, &locale).pop() {
            Some((path, _)) => path,
            None => continue,
        };
        write(&path, &values, group != "*")?;
        if let Ok(mut files) = FILES.write() {
            files.remove(&path);
        }
        written.push(path);
    }

    if clear {
        for mut line in lines {
            let mut texts = line.text.clone().map(|json| json.0).unwrap_or_default();
            texts.retain(|locale, _| !locales.is_empty() && !locales.contains(locale));
            let text = (!texts.is_empty()).then_some(Json(texts));
            update!(line { text }).await?;
        }
    }
    Ok(written)
}

/// Merge `values` into the JSON file at `path` (dotted keys nested when `nested`).
fn write(path: &Path, values: &BTreeMap<String, String>, nested: bool) -> laravel::Result<()> {
    let mut current = match std::fs::read_to_string(path)
        .ok()
        .and_then(|json| serde_json::from_str(&json).ok())
    {
        Some(Value::Object(object)) => object,
        _ => Map::new(),
    };
    for (key, value) in values {
        if nested {
            set_dotted(&mut current, key, value);
        } else {
            current.insert(key.clone(), Value::String(value.clone()));
        }
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(laravel::Error::from)?;
    }
    let json =
        serde_json::to_string_pretty(&Value::Object(current)).map_err(laravel::Error::from)?;
    std::fs::write(path, json + "\n").map_err(laravel::Error::from)?;
    Ok(())
}

fn set_dotted(object: &mut Map<String, Value>, key: &str, value: &str) {
    match key.split_once('.') {
        Some((head, rest)) => {
            let child = object
                .entry(head)
                .and_modify(|child| {
                    if !child.is_object() {
                        *child = Value::Object(Map::new());
                    }
                })
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(child) = child {
                set_dotted(child, rest, value);
            }
        }
        None => {
            object.insert(key.to_owned(), Value::String(value.to_owned()));
        }
    }
}

/// `translation-manager:scan`.
#[derive(clap::Parser)]
#[command(
    name = "translation-manager:scan",
    about = "Read the app, JSON and package lang files into the translation_lines table"
)]
pub struct ScanCommand;

#[laravel::console::command]
impl ScanCommand {
    async fn handle(self) -> laravel::Result<()> {
        let count = scan().await?;
        println!("{count} lines scanned for {}.", locales().join(", "));
        Ok(())
    }
}

/// `translation-manager:export [--locale=pt_BR ...] [--clear]`.
#[derive(clap::Parser)]
#[command(
    name = "translation-manager:export",
    about = "Write the database overrides into the lang files"
)]
pub struct ExportCommand {
    /// Only these locales (default: all).
    #[arg(long)]
    locale: Vec<String>,
    /// Remove the exported overrides from the database.
    #[arg(long)]
    clear: bool,
}

#[laravel::console::command]
impl ExportCommand {
    async fn handle(self) -> laravel::Result<()> {
        let files = export(&self.locale, self.clear).await?;
        if files.is_empty() {
            println!("No overrides to export.");
        } else {
            println!("{} files written:", files.len());
            for file in files {
                println!("  - {}", file.display());
            }
        }
        Ok(())
    }
}

/// Reads `TRANSLATION_MANAGER_*`, registers the migration and the two commands.
#[derive(Default)]
pub struct TranslationManagerServiceProvider {
    namespaces: BTreeMap<String, PathBuf>,
}

impl TranslationManagerServiceProvider {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a package namespace: `namespace::group.key` reads `<path>/<locale>/<group>.json`.
    #[must_use]
    pub fn namespace(mut self, namespace: &str, path: impl Into<PathBuf>) -> Self {
        self.namespaces.insert(namespace.to_owned(), path.into());
        self
    }
}

impl ServiceProvider for TranslationManagerServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        let defaults = TranslationManagerConfig::default();
        config.set(TranslationManagerConfig {
            lang_path: env
                .get::<String>("TRANSLATION_MANAGER_LANG_PATH")
                .map_or(defaults.lang_path, PathBuf::from),
            locales: env
                .get::<String>("TRANSLATION_MANAGER_LOCALES")
                .map(|list| {
                    list.split(',')
                        .map(str::trim)
                        .filter(|locale| !locale.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            fallback_locale: env
                .get("APP_FALLBACK_LOCALE")
                .unwrap_or(defaults.fallback_locale),
            cache_store: env.get("TRANSLATION_MANAGER_CACHE_STORE"),
            namespaces: self.namespaces.clone(),
        });
    }

    fn register(&self, app: &mut Registrar) {
        app.migrations().add(migrations());
        app.commands().add::<ScanCommand>();
        app.commands().add::<ExportCommand>();
    }
}

laravel::db::migrations!(fn migrations = "database/migrations");
