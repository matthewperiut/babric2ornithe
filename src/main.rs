use clap::Parser;
use regex::Regex;
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use walkdir::WalkDir;

/// Migration tool for converting Babric-based Minecraft mods to Ornithe.
///
/// Handles mapping migration, test source set management, build.gradle/build.gradle.kts
/// transformations, settings.gradle replacement, and dependency management.
#[derive(Parser, Debug)]
#[command(name = "babric2ornithe")]
#[command(version = env!("CARGO_PKG_VERSION"))]
#[command(about = "Migrate a Babric mod project to Ornithe", long_about = LONG_ABOUT)]
struct Args {
    /// Directory to operate in (defaults to current directory)
    #[arg(long = "dir", default_value = ".")]
    dir: String,

    /// Run migrateMappings to remap sources before converting buildscripts
    #[arg(long = "migrate-mappings")]
    migrate_mappings: bool,

    /// Print version
    #[arg(short = 'v', long = "ver", hide = true)]
    version_flag: bool,
}

const LONG_ABOUT: &str = "\
Migrate a Babric mod project to Ornithe.

This tool performs the following steps:
  1. Merge src/test/java into src/main/java (if test sources exist) so that
     migrateMappings can remap everything together.
  2. Run ./gradlew migrateMappings to remap sources from Babric biny to
     Ornithe biny mappings (if --migrate-mappings is set).
  3. Split remappedSrc back: restore test files to src/test/java, then copy
     the rest to src/main/java.
  4. Transform build.gradle or build.gradle.kts:
     - Replace fabric-loom + babric-loom-extension plugins with
       fabric-loom-remap + ploceus
     - Add ploceus intermediary generation config
     - Replace biny mappings with biny-ornithe + ploceus mappings
     - Add exception/signature/nest dependencies
     - Update Java 17 -> 21
     - Update repositories (add ornithe, matthewperiut, devos)
     - Comment out unavailable mod dependencies, update known ones
     - Add starac + LWJGL exclusion
     - Add test failOnNoDiscoveredTests if test sources exist
  5. Replace settings.gradle(.kts) with Ornithe plugin repositories.
  6. Update gradle.properties with new mapping/dependency versions.
  7. Update gradle wrapper to 9.3.0.

Known dependencies that are preserved and version-updated:
  - StationAPI, GlassConfigAPI, starac, accessory-api,
    cryonicconfig-ornithe, retrocommands";

#[derive(Debug, Deserialize)]
struct KnownJars {
    jars: Vec<KnownJar>,
}

#[derive(Debug, Deserialize)]
struct KnownJar {
    group: String,
    artifact: String,
    version: String,
    #[allow(dead_code)]
    path: String,
    #[allow(dead_code)]
    repo: String,
    #[allow(dead_code)]
    branch: String,
    #[allow(dead_code)]
    commit: String,
}

const KNOWN_JARS_JSON: &str = include_str!("../manifest.json");

const CLASS_MAP_JSON: &str = include_str!("../class_map.json");

fn prompt_migrate_mappings() -> bool {
    println!("Do you want to attempt auto-migrate to latest biny before changing buildscripts to ornithe?");
    // Orange text (ANSI escape: 38;5;208 = orange)
    println!("\x1b[38;5;208mIf you use modules- recommended no, else recommended yes\x1b[0m");
    loop {
        print!("(y/n): ");
        io::stdout().flush().ok();
        let mut input = String::new();
        if io::stdin().read_line(&mut input).is_err() {
            return false;
        }
        match input.trim().to_lowercase().as_str() {
            "y" | "yes" => return true,
            "n" | "no" => return false,
            _ => println!("Please enter y or n."),
        }
    }
}

fn main() {
    // Check if --dir was explicitly provided before parsing
    let dir_explicitly_provided = std::env::args().any(|a| a.starts_with("--dir"));
    let args = Args::parse();

    if args.version_flag {
        println!("babric2ornithe {}", env!("CARGO_PKG_VERSION"));
        std::process::exit(0);
    }

    // Determine whether to run migrateMappings
    let run_migrate_mappings = if args.migrate_mappings {
        true
    } else if dir_explicitly_provided {
        // --dir provided without --migrate-mappings: default off
        false
    } else {
        // Interactive: prompt the user
        prompt_migrate_mappings()
    };

    let base_dir = PathBuf::from(&args.dir).canonicalize().unwrap_or_else(|e| {
        eprintln!("Error: Cannot resolve directory '{}': {}", args.dir, e);
        std::process::exit(1);
    });

    println!("=== babric2ornithe migration tool ===");
    println!("Operating in: {}", base_dir.display());

    let known_jars: KnownJars = match try_fetch_remote_manifest() {
        Some(jars) => {
            println!("Using remote manifest ({} jars)", jars.jars.len());
            jars
        }
        None => {
            let jars: KnownJars = serde_json::from_str(KNOWN_JARS_JSON).unwrap();
            println!("Using embedded manifest ({} jars)", jars.jars.len());
            jars
        }
    };

    // Parse subprojects from settings.gradle
    let subprojects = parse_subprojects(&base_dir);
    if !subprojects.is_empty() {
        println!("Detected {} subprojects: {}", subprojects.len(), subprojects.join(", "));
    }

    // Collect all project directories (root + subprojects)
    let all_project_dirs: Vec<PathBuf> = {
        let mut dirs = vec![base_dir.clone()];
        for sp in &subprojects {
            let sp_dir = base_dir.join(sp);
            if sp_dir.exists() {
                dirs.push(sp_dir);
            }
        }
        dirs
    };

    // Step 1: Pre-migration prep (gradle wrapper, loom version, remove deprecated props)
    println!("\n[1/9] Pre-migration prep...");
    pre_migration_prep(&base_dir);

    // Step 2: Handle test sources for ALL modules
    println!("\n[2/9] Merging test sources into main for mapping migration...");
    // Track test state per project directory
    let mut project_test_paths: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    let mut any_has_test_sources = false;

    for project_dir in &all_project_dirs {
        let test_java_dir = project_dir.join("src/test/java");
        let main_java_dir = project_dir.join("src/main/java");
        let has_test = test_java_dir.exists() && dir_has_files(&test_java_dir);

        if has_test {
            any_has_test_sources = true;
            let test_paths = collect_relative_files(&test_java_dir);
            copy_dir_merge(&test_java_dir, &main_java_dir);
            let display_name = project_dir.strip_prefix(&base_dir)
                .map(|p| if p.as_os_str().is_empty() { "root".to_string() } else { p.display().to_string() })
                .unwrap_or_else(|_| project_dir.display().to_string());
            println!(
                "  [{}] Merged {} test files into main source set.",
                display_name, test_paths.len()
            );
            project_test_paths.push((project_dir.clone(), test_paths));
        }
    }
    if !any_has_test_sources {
        println!("  No test sources found in any module.");
    }

    // Step 3: Run migrateMappings for ALL modules
    if run_migrate_mappings {
        println!("\n[3/9] Running migrateMappings...");
        let gradlew = if cfg!(windows) {
            "gradlew.bat"
        } else {
            "./gradlew"
        };

        // Build task list: root migrateMappings + each subproject's migrateMappings
        let mut gradle_args: Vec<String> = vec!["migrateMappings".to_string()];
        for sp in &subprojects {
            gradle_args.push(format!(":{}:migrateMappings", sp));
        }
        gradle_args.push("--mappings".to_string());
        gradle_args.push("net.glasslauncher:biny:b1.7.3+d90abe9:v2".to_string());

        println!("  Running: {} {}", gradlew, gradle_args.join(" "));

        let status = Command::new(gradlew)
            .args(&gradle_args)
            .current_dir(&base_dir)
            .status();

        match status {
            Ok(s) if s.success() => println!("  migrateMappings completed successfully."),
            Ok(s) => {
                eprintln!(
                    "  Warning: migrateMappings exited with code: {}",
                    s.code().unwrap_or(-1)
                );
            }
            Err(e) => {
                eprintln!("  Error running migrateMappings: {}", e);
                eprintln!("  Continuing with remaining steps...");
            }
        }
    } else {
        println!("\n[3/9] Skipping migrateMappings.");
    }

    // Step 4: Handle remappedSrc for ALL modules
    println!("\n[4/9] Processing remappedSrc...");
    let mut any_remapped = false;
    for project_dir in &all_project_dirs {
        let remapped_src = project_dir.join("remappedSrc");
        if !remapped_src.exists() {
            continue;
        }
        any_remapped = true;

        let display_name = project_dir.strip_prefix(&base_dir)
            .map(|p| if p.as_os_str().is_empty() { "root".to_string() } else { p.display().to_string() })
            .unwrap_or_else(|_| project_dir.display().to_string());
        println!("  [{}] Processing remappedSrc...", display_name);

        let test_java_dir = project_dir.join("src/test/java");
        let main_java_dir = project_dir.join("src/main/java");

        // Restore test files from remappedSrc if this project had test sources
        if let Some((_dir, test_paths)) = project_test_paths.iter().find(|(d, _)| d == project_dir) {
            if !test_paths.is_empty() {
                println!("    Restoring test sources from remappedSrc...");
                let mut restored_count = 0;
                for rel_path in test_paths {
                    let src_file = remapped_src.join(rel_path);
                    let dst_file = test_java_dir.join(rel_path);
                    if src_file.exists() {
                        if let Some(parent) = dst_file.parent() {
                            fs::create_dir_all(parent).ok();
                        }
                        if let Err(e) = fs::copy(&src_file, &dst_file) {
                            eprintln!(
                                "    Warning: Failed to restore test file {}: {}",
                                rel_path.display(),
                                e
                            );
                        } else {
                            fs::remove_file(&src_file).ok();
                            restored_count += 1;
                        }
                    }
                }
                cleanup_empty_dirs(&remapped_src);
                println!("    Restored {} test files.", restored_count);
            }
        }

        // Copy remaining remappedSrc to src/main/java
        if remapped_src.exists() && dir_has_files(&remapped_src) {
            println!("    Copying remaining remappedSrc to src/main/java...");
            copy_dir_merge(&remapped_src, &main_java_dir);
            println!("    Done.");
        }

        // Delete remappedSrc after processing
        if remapped_src.exists() {
            if let Err(e) = fs::remove_dir_all(&remapped_src) {
                eprintln!("    Warning: Failed to delete remappedSrc: {}", e);
            } else {
                println!("    Deleted remappedSrc.");
            }
        }
    }
    if !any_remapped {
        if run_migrate_mappings {
            println!("  No remappedSrc directories found.");
        } else {
            println!("  Skipping (no migration was run).");
        }
    }

    // Step 5: Update build.gradle / build.gradle.kts
    println!("\n[5/9] Updating build configuration...");
    let is_kts = base_dir.join("build.gradle.kts").exists();
    let build_file = if is_kts {
        base_dir.join("build.gradle.kts")
    } else if base_dir.join("build.gradle").exists() {
        base_dir.join("build.gradle")
    } else {
        eprintln!("  Warning: No build.gradle or build.gradle.kts found!");
        PathBuf::new()
    };

    if build_file.exists() {
        let content = fs::read_to_string(&build_file).unwrap_or_default();
        let new_content = transform_build_gradle(&content, is_kts, any_has_test_sources, &known_jars);
        fs::write(&build_file, &new_content).unwrap_or_else(|e| {
            eprintln!("  Error writing {}: {}", build_file.display(), e);
        });
        println!(
            "  Updated {}",
            build_file.file_name().unwrap().to_string_lossy()
        );

        // Step 6: Update gradle.properties with known jar versions
        println!("\n[6/9] Updating gradle.properties...");
        update_gradle_properties(&base_dir, &new_content, &known_jars);
    } else {
        println!("\n[6/9] Skipping gradle.properties (no build file found).");
    }

    // Step 7: Update settings.gradle / settings.gradle.kts
    println!("\n[7/9] Updating settings...");
    update_settings_gradle(&base_dir, is_kts);

    // Step 8: Update gradle wrapper to 9.3.0
    println!("\n[8/9] Updating gradle wrapper...");
    update_gradle_wrapper(&base_dir);

    // Step 9: Rename injected interfaces in fabric.mod.json
    println!("\n[9/9] Renaming injected interfaces...");
    rename_injected_interfaces(&base_dir);

    println!("\n=== Migration complete! ===");
    println!("Please review the changes and adjust as needed.");
    if any_has_test_sources {
        println!("Note: Test sources were detected and handled.");
    }
    if !subprojects.is_empty() {
        println!("Note: {} subprojects were included in the migration.", subprojects.len());
    }
}

// ─── Subproject Parsing ─────────────────────────────────────────────────────────

fn parse_subprojects(base_dir: &Path) -> Vec<String> {
    let settings_file = if base_dir.join("settings.gradle.kts").exists() {
        base_dir.join("settings.gradle.kts")
    } else {
        base_dir.join("settings.gradle")
    };

    let content = fs::read_to_string(&settings_file).unwrap_or_default();
    let re = Regex::new(r#"(?m)include\s+['"]([^'"]+)['"]"#).unwrap();
    re.captures_iter(&content)
        .map(|cap| cap[1].to_string())
        .collect()
}

// ─── File Operations ───────────────────────────────────────────────────────────

// ─── Pre-Migration Prep ─────────────────────────────────────────────────────────

fn pre_migration_prep(base_dir: &Path) {
    // 1. Update gradle wrapper to 9.3.0
    update_gradle_wrapper(base_dir);

    // 2. Update build.gradle(.kts): bump fabric-loom to 1.15.+, remove deprecated props
    let is_kts = base_dir.join("build.gradle.kts").exists();
    let build_file = if is_kts {
        base_dir.join("build.gradle.kts")
    } else if base_dir.join("build.gradle").exists() {
        base_dir.join("build.gradle")
    } else {
        eprintln!("  Warning: No build.gradle or build.gradle.kts found!");
        return;
    };

    if build_file.exists() {
        let mut content = fs::read_to_string(&build_file).unwrap_or_default();

        // Bump fabric-loom version to 1.15.+
        if is_kts {
            let re = Regex::new(r#"id\("fabric-loom"\)\s*version\s*"[^"]*""#).unwrap();
            content = re
                .replace_all(&content, r#"id("fabric-loom") version "1.15.+""#)
                .to_string();
        } else {
            let re = Regex::new(r#"id\s+['"]fabric-loom['"]\s+version\s+['"][^'"]*['"]"#).unwrap();
            content = re
                .replace_all(&content, "id 'fabric-loom' version '1.15.+'")
                .to_string();
        }
        println!("  Updated fabric-loom to 1.15.+");

        // Remove standalone sourceCompatibility/targetCompatibility
        let re = Regex::new(r"(?m)^sourceCompatibility\s*=\s*[^\n]+\n").unwrap();
        content = re.replace_all(&content, "").to_string();
        let re = Regex::new(r"(?m)^targetCompatibility\s*=\s*[^\n]+\n").unwrap();
        content = re.replace_all(&content, "").to_string();
        println!("  Removed standalone sourceCompatibility/targetCompatibility");

        // Remove deprecated standalone archivesBaseName
        let re = Regex::new(r"(?m)^archivesBaseName\s*=\s*[^\n]+\n").unwrap();
        content = re.replace_all(&content, "").to_string();
        println!("  Removed standalone archivesBaseName");

        fs::write(&build_file, &content).unwrap_or_else(|e| {
            eprintln!("  Error writing {}: {}", build_file.display(), e);
        });
    }

    // 3. Make gradlew executable (unix)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let gradlew = base_dir.join("gradlew");
        if gradlew.exists() {
            if let Ok(meta) = fs::metadata(&gradlew) {
                let mut perms = meta.permissions();
                perms.set_mode(0o755);
                fs::set_permissions(&gradlew, perms).ok();
            }
        }
    }
}

// ─── Remote Manifest ────────────────────────────────────────────────────────────

fn get_source_url() -> Option<String> {
    let config_dir = if cfg!(windows) {
        std::env::var("LOCALAPPDATA")
            .ok()
            .map(|d| PathBuf::from(d).join("babric2ornithe"))
    } else {
        std::env::var("HOME")
            .ok()
            .map(|d| PathBuf::from(d).join(".config").join("babric2ornithe"))
    }?;
    let url = fs::read_to_string(config_dir.join("source_url")).ok()?;
    let url = url.trim().to_string();
    if url.is_empty() { None } else { Some(url) }
}

fn try_fetch_remote_manifest() -> Option<KnownJars> {
    let base_url = get_source_url()?;

    // Strip trailing slash for clean URL joining
    let base = base_url.trim_end_matches('/');

    // Try: BASE_URL/../manifest.json  then  BASE_URL/manifest.json
    let parent = base.rsplit_once('/').map(|(p, _)| p).unwrap_or(base);
    let urls = [
        format!("{}/manifest.json", parent),
        format!("{}/manifest.json", base),
    ];

    for url in &urls {
        if let Some(body) = fetch_url(url) {
            if let Ok(jars) = serde_json::from_str::<KnownJars>(&body) {
                return Some(jars);
            }
        }
    }

    None
}

fn fetch_url(url: &str) -> Option<String> {
    // Try curl first (available on macOS, Linux, and modern Windows)
    if let Ok(output) = Command::new("curl")
        .args(["-fsSL", "--max-time", "3", url])
        .output()
    {
        if output.status.success() {
            return String::from_utf8(output.stdout).ok();
        }
    }

    // Fallback: PowerShell on Windows
    if cfg!(windows) {
        let ps_cmd = format!(
            "(Invoke-WebRequest -Uri '{}' -UseBasicParsing -TimeoutSec 3).Content",
            url
        );
        if let Ok(output) = Command::new("powershell")
            .args(["-NoProfile", "-Command", &ps_cmd])
            .output()
        {
            if output.status.success() {
                return String::from_utf8(output.stdout).ok();
            }
        }
    }

    None
}

// ─── File Operations ───────────────────────────────────────────────────────────

fn dir_has_files(dir: &Path) -> bool {
    if !dir.exists() {
        return false;
    }
    WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .any(|e| e.file_type().is_file())
}

fn collect_relative_files(base: &Path) -> Vec<PathBuf> {
    WalkDir::new(base)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.path().strip_prefix(base).ok().map(|p| p.to_path_buf()))
        .collect()
}

fn copy_dir_merge(src: &Path, dst: &Path) {
    for entry in WalkDir::new(src).into_iter().filter_map(|e| e.ok()) {
        let rel = entry.path().strip_prefix(src).unwrap();
        let target = dst.join(rel);

        if entry.file_type().is_dir() {
            fs::create_dir_all(&target).ok();
        } else if entry.file_type().is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).ok();
            }
            if let Err(e) = fs::copy(entry.path(), &target) {
                eprintln!(
                    "  Warning: Failed to copy {} -> {}: {}",
                    entry.path().display(),
                    target.display(),
                    e
                );
            }
        }
    }
}

fn cleanup_empty_dirs(dir: &Path) {
    let mut dirs: Vec<PathBuf> = WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_dir())
        .map(|e| e.path().to_path_buf())
        .collect();
    dirs.sort_by(|a, b| b.components().count().cmp(&a.components().count()));
    for d in dirs {
        if d == dir {
            continue;
        }
        if let Ok(mut entries) = fs::read_dir(&d) {
            if entries.next().is_none() {
                fs::remove_dir(&d).ok();
            }
        }
    }
}

// ─── Build Gradle Transformation ───────────────────────────────────────────────

fn transform_build_gradle(
    content: &str,
    is_kts: bool,
    has_test_sources: bool,
    known_jars: &KnownJars,
) -> String {
    let mut result = content.to_string();

    // 1. Replace plugins
    result = replace_plugins(&result, is_kts);

    // 2. Add ploceus block (after plugins block)
    result = add_ploceus_block(&result, is_kts);

    // 3. Remove loom customMinecraftManifest and intermediaryUrl
    result = remove_babric_loom_config(&result);

    // 4. Replace mappings
    result = replace_mappings(&result, is_kts);

    // 5. Add ploceus dependency lines (exceptions, signatures, nests)
    result = add_ploceus_dependencies(&result, is_kts);

    // 6. Replace fabric-loader reference (babric -> net.fabricmc)
    result = replace_fabric_loader(&result, is_kts);

    // 7. Update Java version 17 -> 21
    result = update_java_version(&result);

    // 8. Update repositories
    result = update_repositories(&result, is_kts);

    // 9. Handle mod dependencies (comment out or update known ones)
    result = handle_mod_dependencies(&result, known_jars, is_kts);

    // 10. Add starac dependency + LWJGL exclusion
    result = add_starac_and_lwjgl_exclusion(&result, is_kts);

    // 11. Add failOnNoDiscoveredTests if test sources exist
    if has_test_sources {
        result = add_test_no_fail(&result, is_kts);
    }

    result
}

fn replace_plugins(content: &str, is_kts: bool) -> String {
    let mut result = content.to_string();

    if is_kts {
        // KTS: id("fabric-loom") version "X.Y.Z" -> id("net.fabricmc.fabric-loom-remap") version "1.15.+"
        let re = Regex::new(r#"id\("fabric-loom"\)\s*version\s*"[^"]*""#).unwrap();
        result = re
            .replace_all(
                &result,
                r#"id("net.fabricmc.fabric-loom-remap") version "1.15.+""#,
            )
            .to_string();

        // KTS: id("babric-loom-extension") version "X.Y.Z" -> id("ploceus") version "1.15-SNAPSHOT"
        let re = Regex::new(r#"id\("babric-loom-extension"\)\s*version\s*"[^"]*""#).unwrap();
        result = re
            .replace_all(&result, r#"id("ploceus") version "1.15-SNAPSHOT""#)
            .to_string();

        // Also handle apply(plugin = ...) in allprojects
        result = result.replace(
            r#"apply(plugin = "fabric-loom")"#,
            r#"apply(plugin = "net.fabricmc.fabric-loom-remap")"#,
        );
        result = result.replace(
            r#"apply(plugin = "babric-loom-extension")"#,
            r#"apply(plugin = "ploceus")"#,
        );
    } else {
        // Groovy: id 'fabric-loom' version 'X.Y.Z' or id "fabric-loom" version "X.Y.Z"
        let re = Regex::new(r#"id\s+['"]fabric-loom['"]\s+version\s+['"][^'"]*['"]"#).unwrap();
        result = re
            .replace_all(
                &result,
                "id 'net.fabricmc.fabric-loom-remap' version '1.15.+'",
            )
            .to_string();

        // Groovy: id 'babric-loom-extension' version 'X.Y.Z' or id "babric-loom-extension" version "X.Y.Z"
        let re = Regex::new(r#"id\s+['"]babric-loom-extension['"]\s+version\s+['"][^'"]*['"]"#).unwrap();
        result = re
            .replace_all(&result, "id 'ploceus' version '1.15-SNAPSHOT'")
            .to_string();

        // Groovy: apply plugin: "fabric-loom" / apply plugin: 'fabric-loom'
        let re = Regex::new(r#"apply\s+plugin:\s*['"]fabric-loom['"]"#).unwrap();
        result = re
            .replace_all(&result, "apply plugin: 'net.fabricmc.fabric-loom-remap'")
            .to_string();
        let re = Regex::new(r#"apply\s+plugin:\s*['"]babric-loom-extension['"]"#).unwrap();
        result = re
            .replace_all(&result, "apply plugin: 'ploceus'")
            .to_string();
    }

    result
}

fn add_ploceus_block(content: &str, _is_kts: bool) -> String {
    // Don't add if already present
    if content.contains("ploceus {") || content.contains("ploceus{") {
        return content.to_string();
    }

    // Check if ploceus plugin is applied inside allprojects block
    let allprojects_applies_ploceus = if let Some((ap_start, ap_end)) = find_block_range(content, "allprojects") {
        let ap_block = &content[ap_start..ap_end];
        ap_block.contains("ploceus") || ap_block.contains("babric-loom-extension")
    } else {
        false
    };

    if allprojects_applies_ploceus {
        // Insert ploceus config inside allprojects, after apply plugin lines
        if let Some((ap_start, ap_end)) = find_block_range(content, "allprojects") {
            let ap_block = &content[ap_start..ap_end];

            // Detect indentation inside allprojects
            let inner_indent = detect_block_inner_indent(ap_block);

            let ploceus_block = format!(
                "\n{inner_indent}ploceus {{\n{inner_indent}\tsetIntermediaryGeneration(2)\n{inner_indent}}}\n"
            );

            // Find the last apply plugin line inside allprojects to insert after
            let re = Regex::new(r"(?m)apply\s+plugin:.*\n").unwrap();
            let last_apply = re.find_iter(ap_block).last();

            let insert_pos = if let Some(m) = last_apply {
                ap_start + m.end()
            } else {
                // Insert after the opening brace line of allprojects
                let brace_pos = ap_block.find('{').unwrap();
                let after_brace = ap_block[brace_pos + 1..].find('\n')
                    .map(|p| ap_start + brace_pos + 1 + p + 1)
                    .unwrap_or(ap_start + brace_pos + 1);
                after_brace
            };

            let mut result = content.to_string();
            result.insert_str(insert_pos, &ploceus_block);
            return result;
        }
    }

    // Default: insert after plugins block at root level
    let ploceus_block = "\nploceus {\n\tsetIntermediaryGeneration(2)\n}\n";

    if let Some(pos) = find_block_end(content, "plugins") {
        let insert_pos = pos + 1;
        let mut result = content.to_string();
        result.insert_str(insert_pos, ploceus_block);
        result
    } else {
        format!("{}{}", content, ploceus_block)
    }
}

/// Detect the indentation used by lines inside a block (first non-empty content line after the opening brace)
fn detect_block_inner_indent(block: &str) -> String {
    // Find the opening brace, then look at lines after it
    let brace_pos = match block.find('{') {
        Some(p) => p,
        None => return "\t".to_string(),
    };
    // Get content after the opening brace
    let after_brace = &block[brace_pos + 1..];
    for line in after_brace.lines().skip(1) {  // skip remainder of the brace line
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "{" || trimmed == "}" {
            continue;
        }
        let indent_len = line.len() - trimmed.len();
        return line[..indent_len].to_string();
    }
    "\t".to_string()
}

fn remove_babric_loom_config(content: &str) -> String {
    let mut result = content.to_string();

    // Remove customMinecraftManifest line
    let re = Regex::new(r"(?m)^[^\n]*customMinecraftManifest[^\n]*\n?").unwrap();
    result = re.replace_all(&result, "").to_string();

    // Remove intermediaryUrl line
    let re = Regex::new(r"(?m)^[^\n]*intermediaryUrl[^\n]*\n?").unwrap();
    result = re.replace_all(&result, "").to_string();

    // Remove babric { ... } block if present
    if let Some(start) = result.find("babric {") {
        if let Some(end_offset) = find_matching_brace(&result[start..]) {
            let end = start + end_offset + 1;
            let mut actual_end = end;
            while actual_end < result.len()
                && result.as_bytes().get(actual_end) == Some(&b'\n')
            {
                actual_end += 1;
            }
            result = format!("{}{}", &result[..start], &result[actual_end..]);
        }
    }

    // Clean up loom blocks that became empty (only whitespace left inside)
    // We need to be careful: only remove if they truly have nothing meaningful
    let re_empty_loom =
        Regex::new(r"(?m)^loom\s*\{\s*\}\s*\n?").unwrap();
    result = re_empty_loom.replace_all(&result, "").to_string();

    result
}

fn replace_mappings(content: &str, is_kts: bool) -> String {
    let mut result = content.to_string();

    // NOTE: Use NoExpand to prevent $ being interpreted as capture group references
    let replacement_kts = r#"mappings(ploceus.mappings("net.glasslauncher:biny-ornithe:b1.7.3+build.${project.properties["biny_mappings"]}:mergedv2"))"#;
    let replacement_groovy = r#"mappings(ploceus.mappings("net.glasslauncher:biny-ornithe:b1.7.3+build.${project.biny_mappings}:mergedv2"))"#;

    if is_kts {
        // KTS form: mappings("net.glasslauncher:biny:${...}:v2")
        let re = Regex::new(r#"mappings\([^)]*"net\.glasslauncher:biny:[^"]*:v2"[^)]*\)"#)
            .unwrap();
        if re.is_match(&result) {
            result = re.replace_all(&result, regex::NoExpand(replacement_kts)).to_string();
            return result;
        }

        // Fallback: replace any mappings(...) line in dependencies
        let re = Regex::new(r#"(?m)^(\s*)mappings\(.*\)\s*$"#).unwrap();
        if let Some(mat) = re.find(&result) {
            let line_start = mat.start();
            let line_end = mat.end();
            let indent = &result[line_start..line_start + result[line_start..].find(|c: char| !c.is_whitespace()).unwrap_or(0)];
            let replacement = format!("{}{}", indent, replacement_kts);
            result = format!("{}{}{}", &result[..line_start], replacement, &result[line_end..]);
            return result;
        }
    } else {
        // Groovy form: mappings "net.glasslauncher:biny:...:v2"
        let re =
            Regex::new(r#"mappings\s+"net\.glasslauncher:biny:[^"]*:v2""#).unwrap();
        if re.is_match(&result) {
            result = re.replace_all(&result, regex::NoExpand(replacement_groovy)).to_string();
            return result;
        }

        // Groovy mappings(...) form
        let re = Regex::new(r#"mappings\s*\([^)]*"net\.glasslauncher:biny:[^"]*:v2"[^)]*\)"#)
            .unwrap();
        if re.is_match(&result) {
            result = re.replace_all(&result, regex::NoExpand(replacement_groovy)).to_string();
            return result;
        }

        // Fallback: replace any mappings line (handles non-standard mappings like BIN-Mappings-BH)
        let re = Regex::new(r#"(?m)^(\s*)mappings\s+[^\n]+$"#).unwrap();
        if let Some(mat) = re.find(&result) {
            let line_start = mat.start();
            let line_end = mat.end();
            let indent = &result[line_start..line_start + result[line_start..].find(|c: char| !c.is_whitespace()).unwrap_or(0)];
            let replacement = format!("{}{}", indent, replacement_groovy);
            result = format!("{}{}{}", &result[..line_start], replacement, &result[line_end..]);
            return result;
        }
    }

    result
}

fn add_ploceus_dependencies(content: &str, is_kts: bool) -> String {
    // Don't add if already present
    if content.contains("clientExceptions") || content.contains("\"clientExceptions\"") {
        return content.to_string();
    }

    // Find the mappings line and insert after it
    // Try ploceus.mappings first, then fall back to any "mappings" line in dependencies
    let mappings_pos = content.find("mappings(ploceus.mappings(")
        .or_else(|| {
            // Fallback: find any line starting with whitespace + "mappings"
            let re = Regex::new(r"(?m)^\s*mappings[\s(]").unwrap();
            re.find(content).map(|m| m.start())
        });

    if let Some(start) = mappings_pos {
        // Detect indent from the mappings line
        let line_start = content[..start].rfind('\n').map(|p| p + 1).unwrap_or(0);
        let mappings_line = &content[line_start..];
        let indent = &mappings_line[..mappings_line.len() - mappings_line.trim_start().len()];

        let ploceus_deps = if is_kts {
            format!(
                "\n\
                 {indent}\"clientExceptions\"(ploceus.raven(project.properties[\"client_raven_build\"] as String, \"client\"))\n\
                 {indent}\"serverExceptions\"(ploceus.raven(project.properties[\"server_raven_build\"] as String, \"server\"))\n\
                 {indent}\"clientSignatures\"(ploceus.sparrow(project.properties[\"client_sparrow_build\"] as String, \"client\"))\n\
                 {indent}\"serverSignatures\"(ploceus.sparrow(project.properties[\"server_sparrow_build\"] as String, \"server\"))\n\
                 {indent}\"clientNests\"(\"net.glasslauncher:biny-nests:b1.7.3-client+build.2\")\n\
                 {indent}\"serverNests\"(\"net.glasslauncher:biny-nests:b1.7.3-server+build.2\")\n",
                indent = indent,
            )
        } else {
            format!(
                "\n\
                 {indent}clientExceptions ploceus.raven(project.client_raven_build, 'client')\n\
                 {indent}serverExceptions ploceus.raven(project.server_raven_build, 'server')\n\
                 {indent}clientSignatures ploceus.sparrow(project.client_sparrow_build, 'client')\n\
                 {indent}serverSignatures ploceus.sparrow(project.server_sparrow_build, 'server')\n\
                 {indent}\"clientNests\"(\"net.glasslauncher:biny-nests:b1.7.3-client+build.2\")\n\
                 {indent}\"serverNests\"(\"net.glasslauncher:biny-nests:b1.7.3-server+build.2\")\n",
                indent = indent,
            )
        };

        // Find end of this line (handle possible multi-paren expressions)
        let line_end = content[start..]
            .find('\n')
            .map(|p| start + p + 1)
            .unwrap_or(content.len());

        let mut result = content.to_string();
        result.insert_str(line_end, &ploceus_deps);
        return result;
    }

    content.to_string()
}

fn replace_fabric_loader(content: &str, is_kts: bool) -> String {
    let mut result = content.to_string();

    if is_kts {
        result = result.replace(
            "modImplementation(\"babric:fabric-loader:",
            "modImplementation(\"net.fabricmc:fabric-loader:",
        );
    } else {
        result = result.replace(
            "modImplementation \"babric:fabric-loader:",
            "modImplementation \"net.fabricmc:fabric-loader:",
        );
        result = result.replace(
            "modImplementation 'babric:fabric-loader:",
            "modImplementation 'net.fabricmc:fabric-loader:",
        );
    }

    result
}

fn update_java_version(content: &str) -> String {
    let mut result = content.to_string();

    result = result.replace("JavaVersion.VERSION_17", "JavaVersion.VERSION_21");
    result = result.replace("JavaLanguageVersion.of(17)", "JavaLanguageVersion.of(21)");

    let re = Regex::new(r"options\.release\s*=\s*17").unwrap();
    result = re.replace_all(&result, "options.release = 21").to_string();

    // Remove standalone sourceCompatibility/targetCompatibility lines
    // (not java.sourceCompatibility — those are fine)
    // options.release in JavaCompile task handles this now
    let re = Regex::new(r"(?m)^sourceCompatibility\s*=\s*[^\n]+\n").unwrap();
    result = re.replace_all(&result, "").to_string();
    let re = Regex::new(r"(?m)^targetCompatibility\s*=\s*[^\n]+\n").unwrap();
    result = re.replace_all(&result, "").to_string();

    // Remove deprecated standalone archivesBaseName (Gradle 9 doesn't support it)
    let re = Regex::new(r"(?m)^archivesBaseName\s*=\s*[^\n]+\n").unwrap();
    result = re.replace_all(&result, "").to_string();

    // Rename remaining references (e.g. project.archivesBaseName) to Gradle 9 form
    result = result.replace("archivesBaseName", "archives_base_name");

    // Update comments
    result = result.replace(
        "Loom also requires J17.",
        "Loom requires J21.",
    );
    result = result.replace(
        "// Minecraft 1.18 (1.18-pre2) upwards uses Java 17.\n\t// Loom requires J21.",
        "// Loom requires J21.",
    );
    result = result.replace(
        "// Minecraft 1.18 (1.18-pre2) upwards uses Java 17.\n    // Loom requires J21.",
        "// Loom requires J21.",
    );

    result
}

fn update_repositories(content: &str, is_kts: bool) -> String {
    let mut result = content.to_string();

    // Preserve existing repositories block, just add new repos that are missing
    if let Some((start, end)) = find_toplevel_repositories_block(&result) {
        let repos_block = &result[start..end];

        // Detect indentation from existing maven lines
        let indent = detect_repos_indent(repos_block);

        // Repos to add if not already present
        let repos_to_add: Vec<(&str, String)> = if is_kts {
            vec![
                ("maven.ornithemc.net/releases", format!("{}maven(\"https://maven.ornithemc.net/releases\")", indent)),
                ("mvn.devos.one", format!("{}maven(\"https://mvn.devos.one/releases\")", indent)),
                ("matthewperiut.github.io", format!("{}maven(\"https://matthewperiut.github.io/repository\")", indent)),
            ]
        } else {
            vec![
                ("maven.ornithemc.net/releases", format!("{}maven {{ url = \"https://maven.ornithemc.net/releases\" }}", indent)),
                ("mvn.devos.one", format!("{}maven {{ url = \"https://mvn.devos.one/releases\" }}", indent)),
                ("matthewperiut.github.io", format!("{}maven {{ url = \"https://matthewperiut.github.io/repository\" }}", indent)),
            ]
        };

        let mut insert_text = String::new();
        for (url_key, repo_line) in &repos_to_add {
            if !repos_block.contains(url_key) {
                insert_text.push('\n');
                insert_text.push_str(repo_line);
            }
        }

        if !insert_text.is_empty() {
            // Insert before the closing } of the repos block
            // Find the last newline before }, insert our repos there
            let close_pos = end - 1; // position of }
            let block_before_close = &result[start..close_pos];
            if let Some(last_nl) = block_before_close.rfind('\n') {
                let insert_at = start + last_nl;
                result.insert_str(insert_at, &insert_text);
            }
        }
    }

    result
}

fn detect_repos_indent(repos_block: &str) -> String {
    for line in repos_block.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("maven") || trimmed.starts_with("exclusiveContent") {
            let indent_end = line.len() - trimmed.len();
            return line[..indent_end].to_string();
        }
    }
    "\t\t".to_string()
}

fn find_toplevel_repositories_block(content: &str) -> Option<(usize, usize)> {
    let re = Regex::new(r"(?m)^(\s*)repositories\s*\{").unwrap();

    for mat in re.find_iter(content) {
        let start = mat.start();
        let before = &content[..start];

        // Check indentation
        let line_start = before.rfind('\n').map(|p| p + 1).unwrap_or(0);
        let indent = &content[line_start..start];
        let indent_level = indent.len() - indent.trim_start().len();

        // Top-level repos have 0 indent (or are at start of allprojects/subprojects which is <=1 tab)
        if indent_level > 1 {
            continue;
        }

        // Skip if this is inside publishing {} by checking the nearest enclosing context
        let trimmed_before = before.trim_end();
        if trimmed_before.ends_with("publishing {")
            || trimmed_before.ends_with("publishing{")
        {
            continue;
        }

        // Check it's not part of "publishing {" on a previous line with only whitespace between
        let last_lines: Vec<&str> = trimmed_before.lines().rev().take(3).collect();
        let is_in_publishing = last_lines
            .iter()
            .any(|l| l.trim() == "publishing {" || l.trim() == "publishing{");
        if is_in_publishing && indent_level > 0 {
            continue;
        }

        let brace_pos = content[start..].find('{').unwrap() + start;
        if let Some(end_offset) = find_matching_brace(&content[brace_pos..]) {
            return Some((start, brace_pos + end_offset + 1));
        }
    }

    None
}

fn handle_mod_dependencies(content: &str, known_jars: &KnownJars, is_kts: bool) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let mut result_lines: Vec<String> = Vec::new();

    // Regex to extract group:artifact:version from dependency lines
    let dep_re = Regex::new(r#"['"]([^'"/:]+(?:\.[^'"/:]+)*):([^'"/:]+):([^'")\s}]+)"#).unwrap();

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        // Skip already-commented lines
        if trimmed.starts_with("//") {
            result_lines.push(line.to_string());
            i += 1;
            continue;
        }

        // Check if this line is a mod dependency line
        let is_mod_dep = is_mod_dependency_line(trimmed);

        if !is_mod_dep {
            result_lines.push(line.to_string());
            i += 1;
            continue;
        }

        // Extract group:artifact from the line
        if let Some(caps) = dep_re.captures(line) {
            let group = caps.get(1).unwrap().as_str();
            let artifact = caps.get(2).unwrap().as_str();

            let is_loader = artifact == "fabric-loader";

            if is_loader {
                result_lines.push(line.to_string());
                i += 1;
                continue;
            }

            // Match by (group, artifact) or by artifact alone for maven.modrinth proxy
            // Normalize hyphens for modrinth matching (e.g. "bh-creative" -> "bhcreative" matches "BHCreative")
            let known_jar_opt = known_jars.jars.iter().find(|j| {
                (j.group == group && j.artifact == artifact)
                    || (group == "maven.modrinth" && {
                        let norm_manifest = j.artifact.to_lowercase().replace('-', "");
                        let norm_dep = artifact.to_lowercase().replace('-', "");
                        norm_manifest == norm_dep
                    })
            });

            if let Some(known_jar) = known_jar_opt {

                // Use the real group/artifact from the manifest (not modrinth proxy)
                let real_group = &known_jar.group;
                let real_artifact = &known_jar.artifact;
                let prop_name = artifact_to_property_name(real_artifact);

                // Detect multi-line block and check for transitive = false
                let is_multiline = has_trailing_open_brace(trimmed)
                    || (i + 1 < lines.len() && lines[i + 1].trim() == "{");
                let has_transitive = if is_multiline {
                    peek_block_for_transitive_false(&lines, i)
                } else {
                    trimmed.contains("transitive") && trimmed.contains("false")
                };

                let new_line =
                    rewrite_known_dep_line(line, real_group, real_artifact, &prop_name, is_kts, known_jar, has_transitive);
                result_lines.push(new_line);

                // If the original had a multi-line block, consume it and preserve non-babric content
                if is_multiline {
                    let mut preserved_lines: Vec<String> = Vec::new();
                    if !has_trailing_open_brace(trimmed) {
                        // '{' is on the next line
                        i += 1;
                    }
                    i += 1;
                    while i < lines.len() {
                        let inner_trimmed = lines[i].trim();
                        if inner_trimmed == "}" {
                            i += 1;
                            break;
                        }
                        // Keep non-babric, non-transitive block content
                        let is_babric_exclude = inner_trimmed.contains("exclude") && inner_trimmed.contains("babric");
                        let is_transitive = inner_trimmed.contains("transitive") && inner_trimmed.contains("false");
                        if !is_babric_exclude && !is_transitive && !inner_trimmed.is_empty() {
                            preserved_lines.push(lines[i].to_string());
                        }
                        i += 1;
                    }
                    // If there are preserved lines, append them as a block after the rewritten dep
                    if !preserved_lines.is_empty() {
                        let indent = get_indent(line);
                        // Rewrite the last line to open a block
                        if let Some(last) = result_lines.last_mut() {
                            if !last.trim_end().ends_with('{') {
                                last.push_str(" {");
                            }
                        }
                        for pl in &preserved_lines {
                            result_lines.push(pl.clone());
                        }
                        result_lines.push(format!("{}}}", indent));
                    }
                    continue;
                }
            } else {
                // Unknown mod dependency - comment it out
                let indent = get_indent(line);
                result_lines.push(format!(
                    "{}// TODO: babric2ornithe - verify this dependency is available for ornithe",
                    indent
                ));
                result_lines.push(format!("{}// {}", indent, trimmed));

                // If there's a multi-line block, comment that too
                if has_trailing_open_brace(trimmed)
                    || (i + 1 < lines.len() && lines[i + 1].trim() == "{")
                {
                    if !has_trailing_open_brace(trimmed) {
                        // Next line is {
                        i += 1;
                        result_lines
                            .push(format!("{}// {}", indent, lines[i].trim()));
                    }
                    i += 1;
                    while i < lines.len() {
                        let inner = lines[i];
                        result_lines.push(format!("{}// {}", indent, inner.trim()));
                        if inner.trim() == "}" {
                            break;
                        }
                        i += 1;
                    }
                }
            }
        } else {
            // Couldn't parse the dep coordinates - comment it out
            let indent = get_indent(line);
            result_lines.push(format!(
                "{}// TODO: babric2ornithe - could not parse this mod dependency",
                indent
            ));
            result_lines.push(format!("{}// {}", indent, trimmed));
        }

        i += 1;
    }

    let mut joined = result_lines.join("\n");
    // Preserve trailing newline if original had one
    if content.ends_with('\n') && !joined.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

fn is_mod_dependency_line(trimmed: &str) -> bool {
    let prefixes = [
        "modImplementation",
        "modRuntimeOnly",
        "modRuntime ",
        "modRuntime(",
        "modCompileOnly",
        "modLocalRuntime",
        "include modImplementation",
        "include modRuntime",
    ];

    prefixes.iter().any(|p| trimmed.starts_with(p))
}

fn get_indent(line: &str) -> &str {
    let trimmed_len = line.trim_start().len();
    &line[..line.len() - trimmed_len]
}

/// Check if a trimmed line ends with a block-opening '{' that is NOT part of
/// Gradle string interpolation like ${...}. Works by counting braces: ${...}
/// pairs are balanced, so a trailing '{' that opens a block will have more
/// opens than closes.
fn has_trailing_open_brace(trimmed: &str) -> bool {
    if !trimmed.ends_with('{') {
        return false;
    }
    let opens = trimmed.chars().filter(|&c| c == '{').count();
    let closes = trimmed.chars().filter(|&c| c == '}').count();
    opens > closes
}

/// Look ahead in lines from start_idx+1 to find if the multi-line block
/// contains "transitive = false" or "transitive false"
fn peek_block_for_transitive_false(lines: &[&str], start_idx: usize) -> bool {
    let mut j = start_idx + 1;
    while j < lines.len() {
        let inner = lines[j].trim();
        if inner == "}" {
            break;
        }
        if inner.contains("transitive") && inner.contains("false") {
            return true;
        }
        j += 1;
    }
    false
}

fn artifact_to_property_name(artifact: &str) -> String {
    match artifact {
        "GlassConfigAPI" => "gcapi_version".to_string(),
        "StationAPI" => "stapi_version".to_string(),
        "accessory-api" => "accessory_version".to_string(),
        "starac" => "starac_version".to_string(),
        "cryonicconfig-ornithe" => "cryonic_config_version".to_string(),
        "retrocommands" => "retrocommands_version".to_string(),
        _ => format!("{}_version", artifact.to_lowercase().replace('-', "_")),
    }
}

fn rewrite_known_dep_line(
    original_line: &str,
    group: &str,
    artifact: &str,
    prop_name: &str,
    is_kts: bool,
    _known_jar: &KnownJar,
    has_transitive_false: bool,
) -> String {
    let indent = get_indent(original_line);
    let trimmed = original_line.trim();

    // Determine the dependency configuration
    let config = if trimmed.starts_with("include modImplementation")
        || trimmed.starts_with("include modRuntime")
    {
        "modImplementation"
    } else if trimmed.starts_with("modImplementation") {
        "modImplementation"
    } else if trimmed.starts_with("modRuntimeOnly") {
        "modRuntimeOnly"
    } else if trimmed.starts_with("modRuntime ") || trimmed.starts_with("modRuntime(") {
        "modRuntimeOnly"
    } else if trimmed.starts_with("modCompileOnly") {
        "modCompileOnly"
    } else if trimmed.starts_with("modLocalRuntime") {
        "modLocalRuntime"
    } else {
        "modImplementation"
    };

    if is_kts {
        let version_ref = format!(
            r#"${{project.properties["{}"]}}"#,
            prop_name
        );
        if has_transitive_false {
            format!(
                "{}{}(\"{}:{}:{}\") {{\n{}\tisTransitive = false\n{}}}",
                indent, config, group, artifact, version_ref, indent, indent
            )
        } else {
            format!(
                "{}{}(\"{}:{}:{}\")",
                indent, config, group, artifact, version_ref
            )
        }
    } else {
        let version_ref = format!("${{project.{}}}", prop_name);
        if has_transitive_false {
            format!(
                "{}{}(\"{}:{}:{}\") {{\n{}\ttransitive = false\n{}}}",
                indent, config, group, artifact, version_ref, indent, indent
            )
        } else {
            format!(
                "{}{}(\"{}:{}:{}\")",
                indent, config, group, artifact, version_ref
            )
        }
    }
}

fn add_starac_and_lwjgl_exclusion(content: &str, is_kts: bool) -> String {
    let mut result = content.to_string();

    // Detect indentation from existing dependency lines
    let dep_indent = detect_dependency_indent(&result);
    // Detect indent level of the dependencies block itself (for sibling blocks like configurations)
    let block_indent = detect_dependencies_block_indent(&result);

    let starac_dep = if is_kts {
        format!("{}modImplementation(\"com.periut:starac:${{project.properties[\"starac_version\"]}}\")", dep_indent)
    } else {
        format!("{}modImplementation \"com.periut:starac:${{project.starac_version}}\"", dep_indent)
    };

    // Remove any existing starac modImplementation so we can re-place it at the end
    let starac_re = Regex::new(r"(?m)^\s*modImplementation[^\n]*com\.periut:starac:[^\n]*\n?").unwrap();
    result = starac_re.replace_all(&result, "").to_string();

    // Always add starac at the end of the dependencies block
    if let Some((_deps_start, deps_end)) = find_block_range(&result, "dependencies") {
        let before_end = &result[..deps_end - 1];
        let insert_pos = before_end.rfind('\n').unwrap_or(deps_end - 2) + 1;
        let insertion = format!("\n{}\n", starac_dep);
        result.insert_str(insert_pos, &insertion);
    }

    // Add LWJGL exclusion if not present
    if !result.contains("org.lwjgl.lwjgl") {
        let inner_indent = format!("{}\t", block_indent);
        let exclusion = if is_kts {
            format!(
                "\n{bi}// Exclude Legacy Fabric LWJGL 2 wrapper (starac provides LWJGL 3)\n{bi}configurations.configureEach {{\n{ii}exclude(group = \"org.lwjgl.lwjgl\")\n{bi}}}\n",
                bi = block_indent, ii = inner_indent
            )
        } else {
            format!(
                "\n{bi}// Exclude Legacy Fabric LWJGL 2 wrapper (starac provides LWJGL 3)\n{bi}configurations.configureEach {{\n{ii}exclude group: 'org.lwjgl.lwjgl'\n{bi}}}\n",
                bi = block_indent, ii = inner_indent
            )
        };

        if let Some((_deps_start, deps_end)) = find_block_range(&result, "dependencies") {
            result.insert_str(deps_end, &exclusion);
        }
    }

    result
}

/// Detect indentation used by dependency lines (modImplementation, implementation, etc.)
fn detect_dependency_indent(content: &str) -> String {
    let re = Regex::new(r"(?m)^(\s+)(modImplementation|implementation|modRuntimeOnly|mappings)[\s(]").unwrap();
    if let Some(caps) = re.captures(content) {
        return caps.get(1).unwrap().as_str().to_string();
    }
    "\t".to_string()
}

/// Detect the indentation of the `dependencies {` line itself
fn detect_dependencies_block_indent(content: &str) -> String {
    // Use [^\S\n]* to match only horizontal whitespace (not newlines)
    let re = Regex::new(r"(?m)^([^\S\n]*)dependencies\s*\{").unwrap();
    if let Some(caps) = re.captures(content) {
        return caps.get(1).unwrap().as_str().to_string();
    }
    String::new()
}

fn add_test_no_fail(content: &str, is_kts: bool) -> String {
    if content.contains("failOnNoDiscoveredTests") {
        return content.to_string();
    }

    let block = if is_kts {
        "\n// Don't fail test task when no tests are discovered (these are mod test classes, not unit tests)\ntasks.withType<Test> {\n    failOnNoDiscoveredTests = false\n}\n"
    } else {
        "\n// Don't fail test task when no tests are discovered (these are mod test classes, not unit tests)\ntasks.withType(Test) {\n    failOnNoDiscoveredTests = false\n}\n"
    };

    let mut result = content.to_string();

    // Insert after configurations.configureEach block if it exists, or after dependencies
    if let Some(pos) = result.find("configurations.configureEach") {
        let brace_start = result[pos..].find('{');
        if let Some(bs) = brace_start {
            if let Some(end_offset) = find_matching_brace(&result[pos + bs..]) {
                let insert_pos = pos + bs + end_offset + 1;
                result.insert_str(insert_pos, block);
                return result;
            }
        }
    }

    // Fallback: after dependencies block
    if let Some((_deps_start, deps_end)) = find_block_range(&result, "dependencies") {
        result.insert_str(deps_end, block);
    } else {
        result.push_str(block);
    }

    result
}

// ─── Gradle Properties ─────────────────────────────────────────────────────────

fn update_gradle_properties(base_dir: &Path, build_content: &str, known_jars: &KnownJars) {
    let props_file = base_dir.join("gradle.properties");
    let mut props_content = if props_file.exists() {
        fs::read_to_string(&props_file).unwrap_or_default()
    } else {
        String::new()
    };

    let ploceus_props = vec![
        ("biny_mappings", "9859f76"),
        ("client_raven_build", "2"),
        ("server_raven_build", "2"),
        ("client_sparrow_build", "2"),
        ("server_sparrow_build", "2"),
    ];

    let mut added_props = Vec::new();

    for (key, value) in &ploceus_props {
        if !props_content.contains(&format!("{}=", key))
            && !props_content.contains(&format!("{} =", key))
        {
            added_props.push(format!("{} = {}", key, value));
        }
    }

    // Add version properties for known jars that appear in build
    // Use regex to match artifact in dependency coordinate context (after ':') to avoid
    // false positives from URL strings or comments containing the artifact name
    for jar in &known_jars.jars {
        let prop_name = artifact_to_property_name(&jar.artifact);
        let artifact_in_dep = Regex::new(&format!(r":{}:", regex::escape(&jar.artifact))).unwrap();
        if artifact_in_dep.is_match(build_content) {
            // Check if property already exists (possibly with old value)
            let has_prop = props_content.contains(&format!("{}=", prop_name))
                || props_content.contains(&format!("{} =", prop_name));
            if has_prop {
                // Update existing property value (allow leading whitespace like tabs)
                let re = Regex::new(&format!(
                    r"(?m)^(\s*){}\s*=\s*.*$",
                    regex::escape(&prop_name)
                ))
                .unwrap();
                props_content = re
                    .replace(&props_content, format!("${{1}}{} = {}", prop_name, jar.version))
                    .to_string();
            } else {
                added_props.push(format!("{} = {}", prop_name, jar.version));
            }
        }
    }

    // Update loader version
    let re = Regex::new(r"(?m)^(\s*)loader_version\s*=\s*(.+)$").unwrap();
    let old_version_owned: Option<String> = re
        .captures(&props_content)
        .and_then(|caps| {
            let v = caps.get(2).unwrap().as_str().trim().to_string();
            if v.starts_with("0.14") || v.starts_with("0.15") {
                Some(v)
            } else {
                None
            }
        });
    if let Some(old_version) = old_version_owned {
        props_content = re
            .replace(&props_content, "${1}loader_version=0.16.9")
            .to_string();
        println!("  Updated loader_version: {} -> 0.16.9", old_version);
    }

    if !added_props.is_empty() {
        if !props_content.ends_with('\n') && !props_content.is_empty() {
            props_content.push('\n');
        }
        props_content.push_str("\n# Added by babric2ornithe\n");
        props_content.push_str(&added_props.join("\n"));
        props_content.push('\n');
    }

    fs::write(&props_file, &props_content).unwrap_or_else(|e| {
        eprintln!("  Error writing gradle.properties: {}", e);
    });
    println!("  Updated gradle.properties");
}

// ─── Settings Gradle ────────────────────────────────────────────────────────────

fn update_settings_gradle(base_dir: &Path, is_kts: bool) {
    let (file_path, content) = if is_kts {
        (
            base_dir.join("settings.gradle.kts"),
            "pluginManagement {\n    repositories {\n        maven(\"https://maven.fabricmc.net/\")\n        maven(\"https://maven.ornithemc.net/releases\")\n        maven(\"https://maven.ornithemc.net/snapshots\")\n        mavenLocal()\n        gradlePluginPortal()\n    }\n}\n",
        )
    } else {
        (
            base_dir.join("settings.gradle"),
            "pluginManagement {\n    repositories {\n        maven{ url = \"https://maven.fabricmc.net/\"}\n        maven{ url = \"https://maven.ornithemc.net/releases\"}\n        maven{ url = \"https://maven.ornithemc.net/snapshots\"}\n        mavenLocal()\n        gradlePluginPortal()\n    }\n}\n",
        )
    };

    // Read existing to preserve rootProject.name and include lines
    let existing = fs::read_to_string(&file_path)
        .or_else(|_| {
            // Try the other format
            let other = if is_kts {
                base_dir.join("settings.gradle")
            } else {
                base_dir.join("settings.gradle.kts")
            };
            fs::read_to_string(&other)
        })
        .unwrap_or_default();

    let mut final_content = content.to_string();

    // Preserve rootProject.name
    let re = Regex::new(r"(?m)^rootProject\.name\s*=.*$").unwrap();
    if let Some(mat) = re.find(&existing) {
        final_content.push('\n');
        final_content.push_str(mat.as_str());
        final_content.push('\n');
    }

    // Preserve include lines
    let re = Regex::new(r"(?m)^include.*$").unwrap();
    for mat in re.find_iter(&existing) {
        final_content.push_str(mat.as_str());
        final_content.push('\n');
    }

    fs::write(&file_path, &final_content).unwrap_or_else(|e| {
        eprintln!(
            "  Error writing {}: {}",
            file_path.file_name().unwrap().to_string_lossy(),
            e
        );
    });

    println!(
        "  Updated {}",
        file_path.file_name().unwrap().to_string_lossy()
    );
}

// ─── Gradle Wrapper ─────────────────────────────────────────────────────────────

fn update_gradle_wrapper(base_dir: &Path) {
    let props_file = base_dir.join("gradle/wrapper/gradle-wrapper.properties");
    if !props_file.exists() {
        println!("  No gradle/wrapper/gradle-wrapper.properties found, skipping.");
        return;
    }

    let content = fs::read_to_string(&props_file).unwrap_or_default();
    let re = Regex::new(r"(?m)^distributionUrl=.*$").unwrap();
    let new_content = re
        .replace(
            &content,
            r"distributionUrl=https\://services.gradle.org/distributions/gradle-9.3.0-bin.zip",
        )
        .to_string();

    fs::write(&props_file, &new_content).unwrap_or_else(|e| {
        eprintln!("  Error writing gradle-wrapper.properties: {}", e);
    });
    println!("  Updated gradle-wrapper.properties to Gradle 9.3.0");
}

// ─── Utility Functions ──────────────────────────────────────────────────────────

fn find_block_end(content: &str, block_name: &str) -> Option<usize> {
    let patterns = [
        format!("{} {{", block_name),
        format!("{}{{", block_name),
    ];

    for pattern in &patterns {
        if let Some(start) = content.find(pattern.as_str()) {
            let brace_pos = content[start..].find('{').unwrap() + start;
            if let Some(end_offset) = find_matching_brace(&content[brace_pos..]) {
                return Some(brace_pos + end_offset);
            }
        }
    }
    None
}

fn find_block_range(content: &str, block_name: &str) -> Option<(usize, usize)> {
    let re = Regex::new(&format!(
        r"(?m)^(\s*){}\s*\{{",
        regex::escape(block_name)
    ))
    .unwrap();

    if let Some(mat) = re.find(content) {
        let start = mat.start();
        let brace_pos = content[start..].find('{').unwrap() + start;
        if let Some(end_offset) = find_matching_brace(&content[brace_pos..]) {
            return Some((start, brace_pos + end_offset + 1));
        }
    }
    None
}

fn find_matching_brace(content: &str) -> Option<usize> {
    let mut depth = 0;
    let mut in_string = false;
    let mut string_char = '"';
    let mut prev_char = ' ';

    for (i, ch) in content.char_indices() {
        if in_string {
            if ch == string_char && prev_char != '\\' {
                in_string = false;
            }
        } else {
            match ch {
                '"' | '\'' => {
                    in_string = true;
                    string_char = ch;
                }
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        prev_char = ch;
    }
    None
}

// ─── Rename Injected Interfaces ─────────────────────────────────────────────────

fn rename_injected_interfaces(base_dir: &Path) {
    let class_map: HashMap<String, String> = serde_json::from_str(CLASS_MAP_JSON).unwrap();
    println!("  Loaded {} class mappings", class_map.len());

    let mut files_found = 0;
    let mut files_modified = 0;
    let mut total_changes = 0;

    for entry in WalkDir::new(base_dir)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !name.starts_with('.')
                && !matches!(
                    name.as_ref(),
                    "node_modules" | "build" | "out" | "target"
                )
        })
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && e.file_name() == "fabric.mod.json")
    {
        files_found += 1;
        let path = entry.path();

        let content = match fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("  Error reading {}: {}", path.display(), e);
                continue;
            }
        };

        // Use simple string find-and-replace to preserve formatting exactly
        let mut new_content = content.clone();
        let mut changes = 0;

        for (old_name, new_name) in &class_map {
            if new_content.contains(old_name.as_str()) {
                new_content = new_content.replace(old_name.as_str(), new_name);
                changes += 1;
            }
        }

        if changes > 0 {
            if let Err(e) = fs::write(path, &new_content) {
                eprintln!("  Error writing {}: {}", path.display(), e);
                continue;
            }
            println!("  {} ({} replacements)", path.display(), changes);
            total_changes += changes;
            files_modified += 1;
        }
    }

    println!("  Files scanned: {}", files_found);
    println!("  Files modified: {}", files_modified);
    println!("  Class name conversions: {}", total_changes);
}
