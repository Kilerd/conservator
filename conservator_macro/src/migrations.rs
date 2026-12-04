//! `embed_migrations!`: embed `<VERSION>_<DESCRIPTION>.sql` files at compile time.

use proc_macro2::{Span, TokenStream};
use quote::quote;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

struct MigrationFile {
    version: i64,
    description: String,
    path: PathBuf,
    checksum: [u8; 32],
}

pub fn handler(input: TokenStream) -> Result<TokenStream, (Span, String)> {
    let dir: syn::LitStr = syn::parse2(input).map_err(|err| {
        (
            err.span(),
            "expected a directory path relative to CARGO_MANIFEST_DIR, \
             e.g. embed_migrations!(\"migrations\")"
                .to_string(),
        )
    })?;
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").map_err(|_| {
        (
            dir.span(),
            "CARGO_MANIFEST_DIR is not set; embed_migrations! must be built by cargo".to_string(),
        )
    })?;
    let files =
        scan(&Path::new(&manifest_dir).join(dir.value())).map_err(|msg| (dir.span(), msg))?;

    let mut entries = Vec::with_capacity(files.len());
    for file in &files {
        let version = file.version;
        let description = &file.description;
        let path = file.path.to_str().ok_or_else(|| {
            (
                dir.span(),
                format!(
                    "migration path '{}' is not valid UTF-8",
                    file.path.display()
                ),
            )
        })?;
        let checksum = file.checksum.iter();
        entries.push(quote! {
            ::conservator::__private::EmbeddedMigration {
                version: #version,
                description: #description,
                sql: ::core::include_str!(#path),
                checksum: [#(#checksum),*],
            }
        });
    }

    Ok(quote! {
        ::conservator::__private::migrator_from_embedded(&[#(#entries),*])
    })
}

/// Collect the migrations in `dir`, sorted by version.
fn scan(dir: &Path) -> Result<Vec<MigrationFile>, String> {
    let read_dir = fs::read_dir(dir).map_err(|err| {
        format!(
            "failed to read migrations directory '{}': {err}",
            dir.display()
        )
    })?;

    let mut migrations = Vec::new();
    for entry in read_dir {
        let entry = entry.map_err(|err| {
            format!(
                "failed to read migrations directory '{}': {err}",
                dir.display()
            )
        })?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some((version, description)) = parse_file_name(file_name)? else {
            continue;
        };
        let sql = fs::read_to_string(&path)
            .map_err(|err| format!("failed to read migration '{}': {err}", path.display()))?;
        let mut checksum = [0u8; 32];
        checksum.copy_from_slice(&Sha256::digest(sql.as_bytes()));
        migrations.push(MigrationFile {
            version,
            description,
            path,
            checksum,
        });
    }

    migrations.sort_by_key(|m| m.version);
    if let Some(pair) = migrations.windows(2).find(|w| w[0].version == w[1].version) {
        return Err(format!(
            "duplicate migration version {}: '{}' and '{}'",
            pair[0].version,
            pair[0].path.display(),
            pair[1].path.display()
        ));
    }

    Ok(migrations)
}

/// Parse `<VERSION>_<DESCRIPTION>.sql` with the same rules as `Migrator::from_path`: files that
/// are not `.sql`, `.down.` files, and names without `_` are skipped (`Ok(None)`); a version
/// that is not an `i64` is an error.
fn parse_file_name(file_name: &str) -> Result<Option<(i64, String)>, String> {
    if !file_name.ends_with(".sql") || file_name.contains(".down.") {
        return Ok(None);
    }
    let Some((version, rest)) = file_name.split_once('_') else {
        return Ok(None);
    };
    let version: i64 = version.parse().map_err(|_| {
        format!(
            "cannot parse version from '{file_name}', expected format: <VERSION>_<DESCRIPTION>.sql"
        )
    })?;
    let description = rest
        .trim_end_matches(".sql")
        .trim_end_matches(".up")
        .replace('_', " ");
    Ok(Some((version, description)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "conservator_embed_migrations_{}_{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_parse_file_name_matches_from_path_rules() {
        assert_eq!(
            parse_file_name("0001_initial_schema.sql").unwrap(),
            Some((1, "initial schema".to_string()))
        );
        assert_eq!(
            parse_file_name("20240101_add_users.up.sql").unwrap(),
            Some((20240101, "add users".to_string()))
        );
        assert_eq!(parse_file_name("0002_add_users.down.sql").unwrap(), None);
        assert_eq!(parse_file_name("README.md").unwrap(), None);
        assert_eq!(parse_file_name("schema.sql").unwrap(), None);
        assert!(parse_file_name("v1_initial.sql").is_err());
    }

    #[test]
    fn test_scan_sorts_hashes_and_skips_non_migrations() {
        let dir = temp_dir("scan");
        fs::write(dir.join("0010_second.sql"), "SELECT 2;").unwrap();
        fs::write(dir.join("0002_first.sql"), "SELECT 1;").unwrap();
        fs::write(dir.join("0002_first.down.sql"), "SELECT 0;").unwrap();
        fs::write(dir.join("notes.txt"), "not a migration").unwrap();
        fs::create_dir(dir.join("0003_directory.sql")).unwrap();

        let migrations = scan(&dir).unwrap();
        let versions: Vec<i64> = migrations.iter().map(|m| m.version).collect();
        assert_eq!(versions, vec![2, 10]);
        assert_eq!(migrations[0].description, "first");
        assert_eq!(
            migrations[0].checksum.as_slice(),
            Sha256::digest(b"SELECT 1;").as_slice()
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_scan_rejects_duplicate_versions_and_missing_dir() {
        let dir = temp_dir("duplicate");
        fs::write(dir.join("0001_a.sql"), "SELECT 1;").unwrap();
        fs::write(dir.join("01_b.sql"), "SELECT 1;").unwrap();
        let err = scan(&dir).err().unwrap();
        assert!(err.contains("duplicate migration version 1"), "{err}");
        fs::remove_dir_all(&dir).unwrap();

        let err = scan(&dir).err().unwrap();
        assert!(err.contains("failed to read migrations directory"), "{err}");
    }
}
