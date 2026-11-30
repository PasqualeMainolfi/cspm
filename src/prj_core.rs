use anyhow::Result;
use serde_json;
use colored::*;
use fs_extra::dir::{ copy, CopyOptions };
use std::{
    process::Command,
    path::Path,
    io::Write,
    collections::{ BTreeSet, HashSet, VecDeque },
    { fs, fs::OpenOptions },
};

use crate::{
    build_dir,
    cmd_exists,
    colored_name,
    colored_name_version,
    colored_version,
    pkg_full_name,
    lock::{ LockFile, LockChild },
    manifest::{ Manifest, MainEntry, MainPackage },
    external_tools::{
        check_risset,
        run_csound_script,
        check_csound_installed,
        run_risset,
        check_gitignore
    },
    registry::{
        CacheMeta,
        RegistryData,
        RegistryMode,
        VersionStatus,
        Version,
        LocalRegistry,
        ModuleTools,
        RemoteRegistry
    },
    common::{
        CSD_MAIN_TEMPLATE,
        UDO_MAIN_TEMPLATE,
        LOCK_FILE,
        LOCK_VERSION,
        DEFAULT_SRC_FOLDER,
        MANIFEST_FILE,
        CS_MODULE_META,
        REMOTE_MREGISTRY,
        REMOTE_PREGISTRY,
        REMOTE_MREGISTRY_INDEX,
        REMOTE_PREGISTRY_INDEX,
        ProjectRoots,
        ProjectRootMode,
        ProjectPaths,
        LogMessageType,
        ProjectInfo,
        ManageToml,
        log_message,
        get_root,
        create_info_file,
        create_gitignore_file
    }
};


pub fn create_project(p_name: String, module_flag: bool, global: bool) -> Result<()> {
    let mut dir_builder = fs::DirBuilder::new();
    dir_builder.recursive(true);
    let pfolder = format!("./{}", p_name);
    let p = Path::new(pfolder.as_str());

    // create src folder
    let p_src = p.join(DEFAULT_SRC_FOLDER);
    dir_builder.create(p_src.clone())?;

    // create project info file
    create_info_file(&p, global)?;
    log_message(LogMessageType::Info(format!("Use global modules folder: {}", global)), Some("CREATE"), true);

    // main script (entry point)
    let (main_ext, project_mode) = if !module_flag { (".csd", "cs-project") } else { (".udo", "cs-module") };
    let main_script = format!("{}{}", p_name, main_ext);

    // create manifest
    log_message(LogMessageType::Info("Create Cspm.toml file".to_string()), Some("CREATE"), true);

    // check if csound is installed
    let cs_version: Option<String> = check_csound_installed();

    let manifest_file = p.join(MANIFEST_FILE);
    let mft = MainPackage {
        name: p_name,
        version: String::from("0.1.0"),
        mode: project_mode.to_string(),
        cs_version: cs_version.unwrap_or("".to_string()),
        ..Default::default()
    };

    let mut main_entry = MainEntry { src: DEFAULT_SRC_FOLDER.to_string(), ..Default::default() };

    let main_template;
    let entry_point = Some(format!("{}/{}", DEFAULT_SRC_FOLDER, main_script));
    match module_flag {
        true => {
            main_entry.udo = entry_point;
            main_template = UDO_MAIN_TEMPLATE;
        },
        false => {
            main_entry.csd = entry_point;
            main_template = CSD_MAIN_TEMPLATE;
        }
    }

    let mut manifest_init = Manifest { package: mft, main: main_entry, ..Default::default()};
    manifest_init.package.include.push("src".to_string()); // include src folder
    Manifest::write_toml(&manifest_file, &manifest_init)?;

    // create main .csd or .udo file
    log_message(LogMessageType::Info("Create src folder and entry point file".to_string()), Some("CREATE"), true);
    let src_file = p_src.join(main_script);
    fs::write(src_file, &main_template)?;

    // create .gitignore
    log_message(LogMessageType::Info("Create .gitignore file".to_string()), Some("CREATE"), true);
    create_gitignore_file(&p)?;

    Ok(())
}

pub fn add_package(name: &str, version: Option<String>, force: bool) -> Result<()> {
    let mut roots = ProjectRoots::new(false)?;
    roots.set_modules_root(None)?;

    let pths = ProjectPaths::new(&roots);

    build_dir!(&pths.cache_folder);
    build_dir!(&pths.modules_folder);

    let mversion = ModuleTools::resolve_module_version(&name, version)?;
    let mut manifest_toml = Manifest::open_toml(&pths.manifest_file)?;

    if let Some(internal_version) = manifest_toml.dependencies.get(name) {
        let parsed_internal_version = Version::parse(&internal_version)?;
        match parsed_internal_version.compare(&Version::parse(&mversion)?) {
            VersionStatus::Old | VersionStatus::Young => {
                log_message(
                    LogMessageType::Info(format!("Remove module {} previously added", colored_name_version!(name, mversion))),
                    Some("ADD"),
                    true
                );

                remove_package(name, force)?;
            },
            VersionStatus::Same => {
                log_message(
                    LogMessageType::Info(format!("Module {} already installed", colored_name_version!(name, mversion))),
                    Some("ADD"),
                    true
                );

                return Ok(());
            }
        }
    }

    // load lockfile
    let mut lockfile: LockFile = if !pths.lock_file.exists() {
        LockFile { version: LOCK_VERSION, ..Default::default() }
    } else {
        LockFile::open_toml(&pths.lock_file)?
    };

    log_message(
        LogMessageType::Info("Check and resolve dependencies...".to_string()),
        Some("ADD"),
        true
    );

    let mut mindex = LocalRegistry::new(&pths.modules_registry, RegistryMode::ModulesMode);
    let mut cindex = LocalRegistry::new(&pths.cache_registry, RegistryMode::CacheMode);

    mindex.read_internal_registry()?;
    cindex.read_internal_registry()?;

    let remote_registry = RemoteRegistry::new(REMOTE_MREGISTRY_INDEX, REMOTE_MREGISTRY);

    let mut visited = HashSet::new();
    resolve_dependencies(
        &pths.cache_folder,
        &pths.modules_folder,
        &name,
        &mversion,
        &mut visited,
        &mut mindex,
        &mut cindex,
        &remote_registry,
        Some(&mut lockfile)
    )?;

    log_message(LogMessageType::Info("Write registry index".to_string()),Some("ADD"),true);

    mindex.write_internal_registry()?;
    cindex.write_internal_registry()?;

    log_message(LogMessageType::Info("Update Cspm.toml file".to_string()),Some("ADD"),true);

    // update manifest (atomic)
    manifest_toml.update_from_file()?;
    manifest_toml.add_dependency(&name, &mversion);

    log_message(
        LogMessageType::Info("Update Cspm.lock file".to_string()),
        Some("ADD"),
        true
    );

    lockfile.package.retain(|p| p.name != manifest_toml.package.name);
    lockfile.package.push(LockChild {
        name: manifest_toml.package.name.clone(),
        version: manifest_toml.package.version.clone(),
        dependencies: manifest_toml.dependencies
            .iter()
            .map(|(d, v)| pkg_full_name!(d, v))
            .collect(),
        ..Default::default()
    });

    LockFile::write_toml(&pths.lock_file, &lockfile)?;
    Manifest::write_toml(&pths.manifest_file, &manifest_toml)?;

    Ok(())
}


pub fn resolve_dependencies(
    cfolder: &Path,
    mfolder: &Path,
    mname: &str,
    version: &str,
    visited: &mut HashSet<String>,
    mindex: &mut LocalRegistry,
    cindex: &mut LocalRegistry,
    remote_registry: &RemoteRegistry,
    mut lockfile: Option<&mut LockFile>
) -> Result<()>
{
    let pfull_name = pkg_full_name!(mname, version);
    if !visited.insert(pfull_name.clone()) { return Ok(()); }

    let cached_module = cfolder.join(&pfull_name);
    let local_module = mfolder.join(&pfull_name);

    let checksum: String;

    let meta_name = format!(".{}@{}_{}", mname, version, CS_MODULE_META);
    let meta_file_path = cached_module.join(meta_name);

    if !cached_module.exists() {

        log_message(
            LogMessageType::Info(
                format!("Module {} not found in cache, downloading...",
                    colored_name_version!(mname, version)
                )
            ),
            Some("RESOLVE-DEPS"),
            true
        );

        remote_registry.download_package(mname, version, cfolder, &cached_module)?;
        checksum = ModuleTools::compute_checksum(&cached_module)?;
        let cm = CacheMeta { source: REMOTE_MREGISTRY.to_string(), checksum: checksum.clone() };
        let meta_json = serde_json::to_string_pretty(&cm)?;
        fs::write(meta_file_path, &meta_json)?;
        cindex.add_entry_to_registry(mname, version);
    } else {
        let meta_string = fs::read_to_string(meta_file_path)?;
        let meta_json: CacheMeta = serde_json::from_str(&meta_string)?;
        checksum = meta_json.checksum;
    }

    // check internal version conflicts
    mindex.check_version_conflicts(mname, version)?;

    if !local_module.exists() {
        let mut coptions = CopyOptions::new();
        coptions.content_only = true;
        copy(&cached_module, &local_module, &coptions)?;

        log_message(
            LogMessageType::Info("Update registry index".to_string()),
            Some("RESOLVE-DEPS"),
            true
        );

        mindex.add_entry_to_registry(mname, &version);
    }

    // read manifest
    let mod_manifest = Manifest::open_toml(&cached_module.join(MANIFEST_FILE))?;

    if let Some(lfile) = lockfile.as_mut() {
        // remove old dependencies and add child to lockfile
        log_message(
            LogMessageType::Info("Add child to Cspm.lock file and remove old dependencies".to_string()),
            Some("RESOLVE-DEPS"),
            true
        );

        lfile.package.retain(|p| !(p.name == mname && p.version == version));
        lfile.plugins = mod_manifest.plugins.clone();
        lfile.package.push(LockChild {
            name: mname.to_string(),
            version: version.to_string(),
            source: remote_registry.resources_url.clone(),
            checksum,
            dependencies: mod_manifest.dependencies
                .iter()
                .map(|(d, v)| pkg_full_name!(d, v))
                .collect(),
        });
    }

    log_message(
        LogMessageType::Info("Resolving dependencies...".to_string()),
        Some("RESOLVE-DEPS"),
        true
    );

    for (name, version) in mod_manifest.dependencies.iter() {
        resolve_dependencies(
            cfolder,
            mfolder,
            name,
            version,
            visited,
            mindex,
            cindex,
            remote_registry,
            lockfile.as_deref_mut()
        )?;
    }

    Ok(())
}

pub fn remove_package(pname: &str, force: bool) -> Result<()> {
    let mut roots = ProjectRoots::new(false)?;
    roots.set_modules_root(None)?;

    let pths = ProjectPaths::new(&roots);

    // read manifest for deletion
    let mut manifest_toml = Manifest::open_toml(&pths.manifest_file)?;

    // load lockfile
    let mut lockfile: LockFile = if !pths.lock_file.exists() {
        LockFile { version: LOCK_VERSION, ..Default::default() }
    } else {
        LockFile::open_toml(&pths.lock_file)?
    };

    log_message(
        LogMessageType::Info(format!("Remove module {} from cs_modules folder", colored_name!(pname))),
        Some("REMOVE"),
        true
    );

    match manifest_toml.dependencies.get(pname) {
        Some(_) => { },
        None => {
            log_message(
                LogMessageType::Warning(format!("Undeclared module {} in Cspm.toml file. Check if exists in cs_modules folder", colored_name!(pname))),
                Some("REMOVE"),
                true
            );
        }
    };

    // delete from modules (also dependencies)
    log_message(
        LogMessageType::Info(format!("Remove module {} dependencies", colored_name!(pname))),
        Some("REMOVE"),
        true
    );

    // check version if passed
    let (_, check_version) = ModuleTools::parse_module_name(pname);
    if !check_version.is_empty() {
        if &check_version != &manifest_toml.package.version {
            let mes_err = log_message(
                LogMessageType::Error(
                    format!(
                        "The provided version {} does not match the declared version {} in Cspm.toml",
                        colored_name!(check_version),
                        colored_version!(manifest_toml.package.version)
                    )
                ),
                Some("REMOVE"),
                true
            );

            return Err(anyhow::anyhow!(mes_err));
        }
    }

    let pname_full = pkg_full_name!(pname, manifest_toml.package.version);
    let mut mindex = LocalRegistry::new(&pths.modules_registry, RegistryMode::ModulesMode);
    mindex.read_internal_registry()?;

    remove_helper(&pths.modules_folder, &pname_full, force, &mut mindex, Some(&mut lockfile))?;

    // update registry index
    log_message(
        LogMessageType::Info("Write registry index".to_string()),
        Some("REMOVE"),
        true
    );

    mindex.write_internal_registry()?;

    // delete from manifest
    log_message(
        LogMessageType::Info(format!("Remove module {} from Cspm.toml file", colored_name!(pname))),
        Some("REMOVE"),
        true
    );

    manifest_toml.dependencies.remove(pname);

    // update lockfile
    log_message(
        LogMessageType::Info("Update Cspm.toml and Cspm.lock file".to_string()),
        Some("REMOVE"),
        true
    );

    lockfile.package.retain(|p| p.name != manifest_toml.package.name);
    lockfile.package.push(LockChild {
        name: manifest_toml.package.name.clone(),
        version: manifest_toml.package.version.clone(),
        dependencies: manifest_toml.dependencies
            .iter()
            .map(|(d, v)| pkg_full_name!(d, v))
            .collect(),
        ..Default::default()
    });

    LockFile::write_toml(&pths.lock_file, &lockfile)?;
    Manifest::write_toml(&pths.manifest_file, &manifest_toml)?;
    Ok(())
}

pub fn remove_helper(
    cs_modules_path: &Path,
    pname: &str,
    force: bool,
    mindex: &mut LocalRegistry,
    mut lockfile: Option<&mut LockFile>
) -> Result<()>
{
    let mut queue: VecDeque<String> = VecDeque::new();
    queue.push_back(pname.to_string());

    let mut visited = HashSet::new();

    while let Some(current) = queue.pop_front() {
        if !visited.insert(current.clone()) { continue; }

        let mut is_in = false;
        for entry in cs_modules_path.read_dir()? {
            let entry = entry?;
            let entry_path = entry.path();
            let manifest_path = entry_path.join(MANIFEST_FILE);

            if !manifest_path.exists() { continue; };

            let mtoml = Manifest::open_toml(&manifest_path)?;
            let dset: HashSet<String> = mtoml.dependencies.keys().map(|d| d.to_string()).collect();

            if !force {
                if dset.contains(&current) {

                    log_message(
                        LogMessageType::Warning(
                            format!(
                                "Module {} removal skipped because the module {} depends on it. Use [--force or -f] if you still want to delete",
                                colored_name!(current),
                                colored_name!(mtoml.package.name)
                            )
                        ),
                        Some("REMOVE"),
                        true
                    );

                    is_in = true;
                    break;
                }
            }
        }

        if !is_in {
            let pfolder = cs_modules_path.join(&current);
            let manifest_path = pfolder.join(MANIFEST_FILE);
            if manifest_path.exists() {
                let mtoml = Manifest::open_toml(&manifest_path)?;
                for (dep, ver) in mtoml.dependencies.iter() {
                    let full_name = pkg_full_name!(dep, ver);
                    queue.push_back(full_name);
                }
            }

            if pfolder.exists() {

                log_message(LogMessageType::Info(format!("Remove module {}", colored_name!(current))),
                    Some("REMOVE"),
                    true
                );

                fs::remove_dir_all(&pfolder)?;

                log_message(LogMessageType::Info("Update project registry index".to_string()),
                    Some("REMOVE"),
                    true
                );

                mindex.remove_entry_from_registry(current.clone());
                if let Some(lfile) = lockfile.as_mut() {
                    let (pkg_name, pkg_version) = ModuleTools::parse_module_name(&current);
                    lfile.package.retain(|p| !(p.name == pkg_name && p.version == pkg_version));
                }
            }
        }
    }

    Ok(())
}

pub fn update_package(modules: Option<Vec<String>>, force: bool) -> Result<()> {
    let mut roots = ProjectRoots::new(false)?;
    roots.set_modules_root(None)?;
    let pths = ProjectPaths::new(&roots);
    let mut registry = LocalRegistry::new(&pths.modules_registry, RegistryMode::ModulesMode);
    registry.read_internal_registry()?;

    let manifest = Manifest::open_toml(&pths.manifest_file)?;
    let installed_modules = manifest.dependencies;

    if let Some(mods) = &modules {
        for module in mods.iter() {
            if !installed_modules.contains_key(module) {

                let err_mes = log_message(
                    LogMessageType::Error(
                        format!("Undeclared module {} in Cspm.toml file", colored_name!(module))
                    ),
                    Some("UPDATE-MOD"),
                    false
                );

                return Err(anyhow::anyhow!(err_mes))
            }
        }
    }

    // without explicit modules, update every direct dependency declared in Cspm.toml
    let candidates: Vec<String> = match &modules {
        Some(mods) => mods.clone(),
        None => installed_modules.keys().cloned().collect(),
    };

    let mut to_update: HashSet<String> = HashSet::new();
    {
        for module in candidates.iter() {
            if let Some(rvers) = registry.query_registry(&module) {
                let parsed_registry_version = Version::parse(&rvers)?;
                let latest_version = ModuleTools::resolve_module_version(&module, None)?;
                match parsed_registry_version.compare(&Version::parse(&latest_version)?) {
                    VersionStatus::Young => {
                        log_message(
                            LogMessageType::Info(format!("Module {} is up to date", colored_name!(module))),
                            Some("UPDATE"),
                            true
                        );
                    },
                    VersionStatus::Old => { to_update.insert(pkg_full_name!(module, latest_version)); },
                    VersionStatus::Same => {
                        log_message(
                            LogMessageType::Info(format!("Module {} already exists", colored_name!(module))),
                            Some("UPDATE"),
                            true
                        );
                    },
                }
            } else {
                log_message(
                    LogMessageType::Warning(format!("Module {} does not exists in registry", colored_name!(module))),
                    Some("UPDATE"),
                    true
                );
            }
        }
    }

    for entry in to_update.iter() {
        let (pname, pversion) = ModuleTools::parse_module_name(entry);

        log_message(
            LogMessageType::Info(format!("Remove module {}", colored_name_version!(pname, pversion))),
            Some("UPDATE"),
            true
        );

        // this process must be optimized: read contents of package and remove only if changed
        remove_package(&pname, force)?;

        log_message(
            LogMessageType::Info(format!("Update module {}", colored_name_version!(pname, pversion))),
            Some("UPDATE"),
            true
        );

        // this process must be optimized: add only removed contents (if changed)
        add_package(&pname, Some(pversion), force)?;

        log_message(
            LogMessageType::Info(format!("Module {} is up to date", colored_name!(pname))),
            Some("UPDATE"),
            true
        );

    }

    Ok(())
}

pub fn sync_project() -> Result<()> {
    let mut roots = ProjectRoots::new(true)?;
    roots.set_modules_root(None)?;
    let pths = ProjectPaths::new(&roots);

    let manifest_toml: Manifest = Manifest::open_toml(&pths.manifest_file)?;
    let remote_registry = RemoteRegistry::new(REMOTE_MREGISTRY_INDEX, REMOTE_MREGISTRY);

    log_message(
        LogMessageType::Info("Check project dependencies status".to_string()),
        Some("SYNC"),
        true
    );

    if manifest_toml.dependencies.is_empty() {

        log_message(
            LogMessageType::Info("Nothing to check: empty dependencies section".to_string()),
            Some("SYNC"),
            true
        );

        return Ok(())
    }

    let mut mregistry = LocalRegistry::new(&pths.modules_registry, RegistryMode::ModulesMode);
    mregistry.read_internal_registry()?;

    for (d, v) in manifest_toml.dependencies.iter() {
        if let Ok(pkg) = remote_registry.fetch_and_get(d) {
            if let Some(latest) = ModuleTools::latest_version(&pkg.versions) {
                if *v == latest {
                    log_message(
                        LogMessageType::Info(format!("Module {} is up to date", colored_name!(d))),
                        Some("SYNC"),
                        true
                    );
                } else {
                    log_message(
                        LogMessageType::Info(
                            format!(
                                "Module {} is outdated. Latest available version: {}",
                                colored_name!(d),
                                colored_version!(latest)
                            )
                        ),
                        Some("SYNC"),
                        true
                    );
                }
            } else {
                log_message(
                    LogMessageType::Error(format!("Module {}: no available versions are declared in remote registry", colored_name!(d))),
                    Some("SYNC"),
                    true
                );
            }
        } else {
            log_message(
                LogMessageType::Warning(format!("Module {} not found in remote registry", colored_name!(d))),
                Some("SYNC"),
                true
            );
        }

        let is_in = if let Some(ref reg) = mregistry.registry {
            match reg {
                RegistryData::ModulesRegistry(map) => {
                    if let Some(_) = map.get(d) { true } else { false }
                },
                RegistryData::CacheRegistry(_) => false
            }
        } else {
            let mes_err = log_message(LogMessageType::Error("Failed to read registry".to_string()), Some("SYNC"), false);
            return Err(anyhow::anyhow!(mes_err))
        };

        if !is_in {
            log_message(
                LogMessageType::Warning(format!("Module {} declared in manifest but not available in project environment", colored_name!(d))),
                Some("SYNC"),
                true
            );
        }
    }

    Ok(())
}

pub fn build_from_manifest(global: bool) -> Result<()> {
    let mut roots = ProjectRoots::new(false)?;
    create_info_file(&roots.project_root, global)?;
    roots.set_modules_root(None)?;
    let pths = ProjectPaths::new(&roots);

    // create .gitignore
    log_message(LogMessageType::Info("Create .gitignore file".to_string()), Some("BUILD"), true);
    create_gitignore_file(&roots.project_root)?;

    build_dir!(&pths.cache_folder);
    build_dir!(&pths.modules_folder);

    let manifest: Manifest = Manifest::open_toml(&pths.manifest_file)?;

    // check csound and compare versions
    manifest.check_csound_versions();

    // load lockfile
    let mut lockfile: LockFile = if !pths.lock_file.exists() {
        LockFile { version: LOCK_VERSION, ..Default::default() }
    } else {
        LockFile::open_toml(&pths.lock_file)?
    };

    let mut mindex = LocalRegistry::new(&pths.modules_registry, RegistryMode::ModulesMode);
    let mut cindex = LocalRegistry::new(&pths.cache_registry, RegistryMode::CacheMode);
    mindex.read_internal_registry()?;
    cindex.read_internal_registry()?;


    let mut visited = HashSet::new();

    log_message(
        LogMessageType::Info("Build dependencies from manifest".to_string()),
        Some("BUILD"),
        true
    );

    let remote_registry = RemoteRegistry::new(REMOTE_MREGISTRY_INDEX, REMOTE_MREGISTRY);

    for (name, version) in manifest.dependencies.iter() {
        let mversion = ModuleTools::resolve_module_version(name, Some(version.clone()))?;

        log_message(
            LogMessageType::Info("Check and resolve dependencies...".to_string()),
            Some("BUILD"),
            true
        );

        resolve_dependencies(
            &pths.cache_folder,
            &pths.modules_folder,
            name,
            &mversion,
            &mut visited,
            &mut mindex,
            &mut cindex,
            &remote_registry,
            Some(&mut lockfile)
        )?;
    }

    log_message(
        LogMessageType::Info("Write registry index".to_string()),
        Some("BUILD"),
        true
    );

    mindex.write_internal_registry()?;
    cindex.write_internal_registry()?;

    // build plugins from manifest
    log_message(
        LogMessageType::Info("Check for declared plugins".to_string()),
        Some("BUILD"),
        true
    );

    if manifest.plugins.is_empty() {
        log_message(
            LogMessageType::Info("No plugins declared in Cspm.toml file".to_string()),
            Some("BUILD"),
            true
        );

    } else {
        log_message(
            LogMessageType::Info("Install plugins declared in Cspm.toml file".to_string()),
            Some("BUILD"),
            true
        );

        check_risset()?;
        let mut rsoptions = vec!["install".to_string()];
        rsoptions.extend(manifest.plugins.clone());
        run_risset(&rsoptions)?;
    }

    log_message(
        LogMessageType::Info("Update Cspm.lock file".to_string()),
        Some("BUILD"),
        true
    );

    lockfile.plugins = manifest.plugins;
    lockfile.package.retain(|p| p.name != manifest.package.name);
    lockfile.package.push(LockChild {
        name: manifest.package.name.clone(),
        version: manifest.package.version.clone(),
        dependencies: manifest.dependencies.clone()
            .iter()
            .map(|(d, v)| pkg_full_name!(d, v))
            .collect(),
        ..Default::default()
    });

    log_message(
        LogMessageType::Info("Write Cspm.lock file".to_string()),
        Some("BUILD"),
        true
    );

    LockFile::write_toml(&pths.manifest_file, &lockfile)?;

    Ok(())
}

pub fn build_from_lock(global: bool) -> Result<()> {
    let mut roots = ProjectRoots::new(false)?;
    create_info_file(&roots.project_root, global)?;
    roots.set_modules_root(None)?;
    let pths = ProjectPaths::new(&roots);

    // create .gitignore
    log_message(LogMessageType::Info("Create .gitignore file".to_string()), Some("BUILD"), true);
    create_gitignore_file(&roots.project_root)?;

    log_message(
        LogMessageType::Info("Build project from Cspm.lock file".to_string()),
        Some("BUILD"),
        true
    );

    if !pths.lock_file.exists() {
        let mes_err = log_message(
            LogMessageType::Error("Cspm.lock file not found".to_string()),
            Some("BUILD"),
            false
        );

        return Err(anyhow::anyhow!(mes_err));
    }

    let manifest: Manifest = Manifest::open_toml(&pths.manifest_file)?;
    let lockfile: LockFile = LockFile::open_toml(&pths.lock_file)?;

    // check csound and compare versions
    manifest.check_csound_versions();

    build_dir!(&pths.cache_folder);
    build_dir!(&pths.modules_folder);

    let mut mindex = LocalRegistry::new(&pths.modules_registry, RegistryMode::ModulesMode);
    mindex.read_internal_registry()?;

    log_message(
        LogMessageType::Info("Restoring environment exactly from Cspm.lock...".to_string()),
        Some("BUILD"),
        true
    );

    let remote_mregistry = RemoteRegistry::new(REMOTE_MREGISTRY_INDEX, REMOTE_MREGISTRY);

    for pkg in lockfile.package.iter() {
        if pkg.name == manifest.package.name { continue; }

        let pfull_name = pkg_full_name!(pkg.name, pkg.version);
        let cached_module = pths.cache_folder.join(&pfull_name);
        let local_module = pths.modules_folder.join(&pkg.name);


        if !cached_module.exists() {
            log_message(
                LogMessageType::Info(
                    format!("Downloading exact version {}...", colored_name_version!(pkg.name, pkg.version))
                ),
                Some("BUILD"),
                true
            );

            remote_mregistry.download_package(&pkg.name, &pkg.version, &pths.cache_folder, &cached_module)?;

            let downloaded_checksum = ModuleTools::compute_checksum(&cached_module)?;
            if downloaded_checksum != pkg.checksum {
                fs::remove_dir_all(&cached_module)?;
                let mes_err = log_message(
                    LogMessageType::Error(
                        format!(
                            "Checksum mismatch for {}!\n> Expected: {}\n> Got: {}",
                            colored_name_version!(pkg.name, pkg.version),
                            pkg.checksum,
                            downloaded_checksum
                        )
                    ),
                    Some("SECURITY"),
                    false
                );

                return Err(anyhow::anyhow!(mes_err));
            }

            let meta_name = format!(".{}@{}_{}", pkg.name, pkg.version, CS_MODULE_META);
            let meta_file_path = cached_module.join(meta_name);
            let cm = CacheMeta { source: pkg.source.clone(), checksum: pkg.checksum.clone() };
            let meta_json = serde_json::to_string_pretty(&cm)?;
            fs::write(meta_file_path, &meta_json)?;
        }

        if !local_module.exists() {
            log_message(
                LogMessageType::Info(
                    format!("Extracting {} to cs_modules...", colored_name_version!(pkg.name, pkg.version))
                ),
                Some("BUILD"),
                true
            );

            let mut coptions = CopyOptions::new();
            coptions.content_only = true;
            copy(&cached_module, &local_module, &coptions)?;

            log_message(
                LogMessageType::Info("Update internal registry".to_string()),
                Some("BUILD"),
                true
            );

            mindex.add_entry_to_registry(&pkg.name, &pkg.version);
        }
    }

    log_message(
        LogMessageType::Info("Write registry index".to_string()),
        Some("BUILD"),
        true
    );

    mindex.write_internal_registry()?;

    // rebuild plugins
    log_message(
        LogMessageType::Info("Check for installed plugins".to_string()),
        Some("BUILD"),
        true
    );

    if lockfile.plugins.is_empty() {
        log_message(
            LogMessageType::Info("No plugins declared in Cspm.lock file".to_string()),
            Some("BUILD"),
            true
        );

    } else {
        log_message(
            LogMessageType::Info("Install plugins declared in Cspm.lock file".to_string()),
            Some("BUILD"),
            true
        );

        check_risset()?;
        let mut rsoptions = vec!["install".to_string()];
        rsoptions.extend(lockfile.plugins);
        run_risset(&rsoptions)?;
    }

    log_message(
        LogMessageType::Info("Environment perfectly restored!".to_string()),
        Some("BUILD"),
        true
    );

    Ok(())
}

pub fn reinstall_module(modules: Vec<String>, force: bool) -> Result<()> {
    for module in modules.iter() {
        log_message(
            LogMessageType::Info(format!("Remove module {}", colored_name!(module))),
            Some("REINSTALL"),
            true
        );

        remove_package(&module, force)?;

        log_message(
            LogMessageType::Info(format!("Reinstall module {}", colored_name!(module))),
            Some("REINSTALL"),
            true
        );

        let (mname, mversion) = ModuleTools::parse_module_name(module);
        let version = if !mversion.is_empty() { Some(mversion) } else { None };
        add_package(&mname, version, force)?;
    }

    Ok(())
}

pub fn run_project(csoptions: &Vec<String>) -> Result<()> {

    if !cmd_exists!("csound") {
        let mes_err = log_message(
            LogMessageType::Error(
                "Csound executable not found. Please install csound from <https://github.com/csound/csound/releases>".to_string()
            ),
            Some("RUN"),
            false
        );

        return Err(anyhow::anyhow!(mes_err));
    }

    let mut roots = ProjectRoots::new(false)?;
    roots.set_modules_root(None)?;
    let pths = ProjectPaths::new(&roots);

    let manifest: Manifest = Manifest::open_toml(&pths.manifest_file)?;
    let entry_point: (String, String) = manifest.main.get_entry_point()?;

    if &manifest.package.mode == "cs-module" {
        let mes_err = log_message(LogMessageType::Error("Csound document declared as [cs-module] in Cspm.toml file. Nothing to run".to_string()), Some("RUN"), false);
        return Err(anyhow::anyhow!(mes_err))
    }

    // check deps
    log_message(
        LogMessageType::Info("Check dependencies status".to_string()),
        Some("RUN"),
        true
    );

    manifest.check_manifest_deps(&pths.modules_registry)?;

    log_message(
        LogMessageType::Info("Project is in a healthy state".to_string()),
        Some("RUN"),
        true
    );

    // run csound
    log_message(
        LogMessageType::Info("Running csound script".to_string()),
        Some("RUN"),
        true
    );

    run_csound_script(&entry_point, csoptions)?;

    Ok(())
}

/// risset global options that take a value as the next argument
const RISSET_GLOBAL_OPTS_WITH_VALUE: [&str; 1] = ["--user-plugins-path"];

/// Split risset arguments into (global options, subcommand, subcommand arguments).
/// Global options are the ones placed before the subcommand (e.g. `--update install foo`).
fn split_risset_args(args: &[String]) -> (Vec<String>, Option<String>, Vec<String>) {
    let mut globals = Vec::new();
    let mut iter = args.iter();

    while let Some(arg) = iter.next() {
        if arg.starts_with('-') {
            globals.push(arg.clone());
            if RISSET_GLOBAL_OPTS_WITH_VALUE.contains(&arg.as_str()) {
                if let Some(value) = iter.next() {
                    globals.push(value.clone());
                }
            }
        } else {
            return (globals, Some(arg.clone()), iter.cloned().collect())
        }
    }

    (globals, None, Vec::new())
}

fn is_glob(pattern: &str) -> bool {
    pattern.contains(['*', '?', '['])
}

/// Match a name against a shell-style glob pattern (`*`, `?`, `[...]`), like risset does.
fn glob_match(pattern: &str, name: &str) -> bool {
    if !is_glob(pattern) {
        return pattern == name
    }

    let mut re = String::from("^");
    let mut in_class = false;
    for c in pattern.chars() {
        match c {
            '*' if !in_class => re.push_str(".*"),
            '?' if !in_class => re.push('.'),
            '[' if !in_class => { in_class = true; re.push('[') },
            ']' if in_class => { in_class = false; re.push(']') },
            '!' if in_class && re.ends_with('[') => re.push('^'),
            _ if in_class && c != '\\' => re.push(c),
            _ => re.push_str(&regex::escape(&c.to_string())),
        }
    }
    re.push('$');

    regex::Regex::new(&re).map(|r| r.is_match(name)).unwrap_or(false)
}

pub fn install_plugins(rstoptions: &Vec<String>) -> Result<()> {
    // check if risset is installed
    check_risset()?;
    run_risset(rstoptions)?;

    let (globals, subcommand, subargs) = split_risset_args(rstoptions);
    let action = match subcommand.as_deref() {
        Some(cmd @ ("install" | "remove")) => cmd.to_string(),
        _ => return Ok(()) // other risset commands do not change the manifest
    };

    // plugin names or glob patterns (risset install/remove take no options with values)
    let patterns: Vec<&String> = subargs.iter().filter(|a| !a.starts_with('-')).collect();
    if patterns.is_empty() { return Ok(()) }

    // plugins are recorded only inside a project
    let Ok(proot) = get_root(false, &ProjectRootMode::ProjectRoot, false) else { return Ok(()) };
    let manifest_path = proot.join(MANIFEST_FILE);
    let lockfile_path = proot.join(LOCK_FILE);
    if !manifest_path.is_file() { return Ok(()) }

    let mut mtoml = Manifest::open_toml(&manifest_path)?;
    let mut lockfile: LockFile = if !lockfile_path.exists() {
        LockFile { version: LOCK_VERSION, ..Default::default() }
    } else {
        LockFile::open_toml(&lockfile_path)?
    };

    if action == "install" {
        // resolve names and globs against what risset actually installed
        let installed = list_installed_plugins(&globals)?;
        let mut to_add = BTreeSet::new();

        for pattern in patterns {
            let matched: Vec<&String> = installed.iter().filter(|p| glob_match(pattern, p)).collect();
            if matched.is_empty() {
                log_message(
                    LogMessageType::Warning(
                        format!("{} is not among the installed plugins. Not recorded in Cspm.toml", colored_name!(pattern))
                    ),
                    Some("RISSET"),
                    true
                );
            }
            to_add.extend(matched.into_iter().cloned());
        }

        mtoml.plugins.extend(to_add.iter().cloned());
        lockfile.plugins.extend(to_add);
    } else {
        mtoml.plugins.retain(|plug| !patterns.iter().any(|p| glob_match(p, plug)));
        lockfile.plugins.retain(|plug| !patterns.iter().any(|p| glob_match(p, plug)));
    }

    log_message(LogMessageType::Info("Write Cspm.toml".to_string()), Some("RISSET"), true);
    Manifest::write_toml(&manifest_path, &mtoml)?;

    log_message(LogMessageType::Info("Write Cspm.lock".to_string()), Some("RISSET"), true);
    LockFile::write_toml(&lockfile_path, &lockfile)?;

    Ok(())
}

/// Names of the plugins installed by risset (`risset list --installed --json`).
fn list_installed_plugins(globals: &[String]) -> Result<BTreeSet<String>> {
    let output = Command::new("risset")
        .args(globals.iter().filter(|g| *g != "--update"))
        .args(["list", "--installed", "--json"])
        .output()?;

    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "risset list exited with non-zero status:\n{}",
            String::from_utf8_lossy(&output.stderr)
        ))
    }

    let plugins: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&output.stdout)
        .map_err(|e| anyhow::anyhow!("Cannot parse `risset list --installed --json` output: {}", e))?;

    Ok(plugins.keys().cloned().collect())
}

pub fn publish_module() -> Result<()> {
    let mut roots = ProjectRoots::new(false)?;
    roots.set_modules_root(Some(false))?;
    let pths = ProjectPaths::new(&roots);

    if !pths.manifest_file.exists() {
        let mes_err = log_message(
            LogMessageType::Error(
                "Cspm.toml not found. Are you in a valid cspm Csound project?".to_string()
            ),
            Some("PUBLISH"),
            false
        );

        return Err(anyhow::anyhow!(mes_err));
    }

    let mtoml: Manifest = Manifest::open_toml(&pths.manifest_file)?;
    let name = &mtoml.package.name;
    let version = &mtoml.package.version;
    let authors = &mtoml.package.authors;

    let mut warnings = 0;
    let mut errors = 0;

    // check for declared mode
    if !mtoml.check_module_mode() { warnings += 1; }

    if !pths.lock_file.exists() {
        log_message(LogMessageType::Warning("Cspm.lock file not found".to_string()), Some("PUBLISH"), true);
        warnings += 1;
    }

    if !mtoml.mandatory_fields_exists() { errors += 1; }

    log_message(LogMessageType::Info("Check version format".to_string()), Some("PUBLISH"), true);
    Version::parse(&version)?;

    log_message(
        LogMessageType::Info(format!("Check for remote registry conflicts for {}", colored_name_version!(name, version))),
        Some("PUBLISH"),
        true
    );

    let remote_mregistry = RemoteRegistry::new(REMOTE_MREGISTRY_INDEX, REMOTE_MREGISTRY);
    let remote_pregistry = RemoteRegistry::new(REMOTE_PREGISTRY_INDEX, REMOTE_PREGISTRY);

    if let Ok(entry) = remote_mregistry.fetch_and_get(name) {
        if entry.authors != *authors {
            if entry.versions.contains(&version) {
                log_message(
                    LogMessageType::Error("Module with same name but different authors already exists in registry. Please change the name of the module".to_string()),
                    Some("PUBLISH"),
                    true
                );

                errors += 1;
            }
        }

        if entry.versions.contains(&version) {
            log_message(
                LogMessageType::Warning(format!("Version {} already exists. This will be an update", colored_version!(version))),
                Some("PUBLISH"),
                true
            );

            warnings += 1;
        }
    }

    if let Ok(entry) = remote_pregistry.fetch_and_get(name) {
        if entry.authors != *authors {
            if entry.versions.contains(&version) {
                log_message(
                    LogMessageType::Error("Project with same name but different authors already exists in registry. Please change the name of the project".to_string()),
                    Some("PUBLISH"),
                    true
                );
                errors += 1;
            }
        }
    }

    if !mtoml.src_exists(&roots.project_root) { warnings += 1; }
    if !mtoml.included_files_exists(&roots.project_root) { warnings += 1; }
    if let Err(_) = check_gitignore(&pths) { errors += 1; }

    let warnings_string = format!("{} WARNINGS", warnings);
    let errors_string = format!("{} ERRORS", errors);
    log_message(
        LogMessageType::Info(
            format!("Check terminated with: {} and {}", warnings_string.yellow().bold(), errors_string.red().bold())
        ),
        Some("PUBLISH"),
        true
    );

    if errors >= 1 {
        log_message(
            LogMessageType::Info("Please fix the errors and check again".to_string()),
            Some("PUBLISH"),
            true
        );

        return  Ok(())
    }

    log_message(
        LogMessageType::Info("Done. To publish your module or project:".to_string()),
        Some("PUBLISH"),
        true
    );

    println!("  1. Go to <https://github.com/PasqualeMainolfi/cs-modules> and click 'Fork'");
    println!("  2. Upload the module or project to your forked repository");
    println!("  3. Add your module and version or project to the relative index file [csm-registry.json or csp-registry.json]");
    println!("  4. Open a Pull Request to the official repository.");
    println!("Once approved, your module or project will be available to everyone!");
    println!("Read more about on official git hub repository");

    Ok(())
}

pub fn validate_project() -> Result<()> {
    let mut roots = ProjectRoots::new(true)?;

    log_message(
        LogMessageType::Info("Check modules folder".to_string()),
        Some("VALIDATE"),
        true
    );

    let mut empty_mfolder = false;
    if let Err(_) = roots.set_modules_root(None) {
        log_message(
            LogMessageType::Warning("Modules folder not found".to_string()),
            Some("VALIDATE"),
            true
        );
        empty_mfolder = true;
    }

    let pths = ProjectPaths::new(&roots);
    if !empty_mfolder {
        if !pths.modules_folder.exists() || !pths.modules_folder.is_dir() {
            log_message(
                LogMessageType::Warning("Empty modules folder".to_string()),
                Some("VALIDATE"),
                true
            );
        }

        log_message(
            LogMessageType::Info("Check registry index".to_string()),
            Some("VALIDATE"),
            true
        );

    }

    let mut mindex = LocalRegistry::new(&pths.modules_registry, RegistryMode::ModulesMode);
    mindex.read_internal_registry()?;

    log_message(
        LogMessageType::Info("Check Cspm.toml file".to_string()),
        Some("VALIDATE"),
        true
    );

    let mtoml = match Manifest::open_toml(&pths.manifest_file) {
        Ok(mnf) => mnf,
        Err(e) => {
            let mes_err = log_message(
                LogMessageType::Error(format!("Cspm.toml file not found:\n{}", e)),
                Some("VALIDATE"),
                false
            );

            return Err(anyhow::anyhow!(mes_err))
        }
    };

    // check for declared mode
    mtoml.check_module_mode();
    // check csound and compare versions
    mtoml.check_csound_versions();

    let mut fix = false;
    if let Some(ref mregistry) = mindex.registry {
        for (dep, ver) in mtoml.dependencies.iter() {
            match mregistry {
                RegistryData::ModulesRegistry(data) => {
                    if let Some(version) = data.get(dep) {
                        if version != ver {
                            log_message(
                                LogMessageType::Warning(
                                    format!(
                                        "Module {}: declared version {} not found. Found version {}",
                                        colored_name!(dep), colored_version!(ver), colored_version!(version)
                                    )
                                ),
                                Some("VALIDATE"),
                                true
                            );

                            fix = true;
                        }
                    } else {
                        log_message(
                            LogMessageType::Warning(format!("Module {} not found", colored_name_version!(dep, ver))),
                            Some("VALIDATE"),
                            true
                        );

                        fix = true
                    }
                }
                RegistryData::CacheRegistry(_) => {
                    let mes_err = log_message(
                        LogMessageType::Error("registry index corrupted".to_string()),
                        Some("VALIDATE"),
                        false
                    );

                    return Err(anyhow::anyhow!(mes_err))
                }
            }
        }
    }

    // rebuild
    if !mtoml.dependencies.is_empty() {
        if fix || mindex.registry.is_none() {
            log_message(
                LogMessageType::Info("Repair project dependencies".to_string()),
                Some("VALIDATE"),
                true
            );

            fs::remove_dir_all(&pths.modules_folder)?;
            if pths.lock_file.exists() { fs::remove_file(pths.lock_file)?; }
            let pinfo = ProjectInfo::open_toml(&pths.project_info_file)?;

            log_message(
                LogMessageType::Info("Rebuild project".to_string()),
                Some("VALIDATE"),
                true
            );

            build_from_manifest(pinfo.global_modules)?;
        }
    } else {
        log_message(
            LogMessageType::Info("No dependencies to check".to_string()),
            Some("VALIDATE"),
            true
        );
    }

    if !pths.gitignore_file.exists() {
        log_message(
            LogMessageType::Warning(
                ".gitignore file not found. Creating...".to_string()
            ),
            Some("VALIDATE"),
            true
        );

        create_gitignore_file(&roots.project_root)?;
    } else {
        let gitignore_content = fs::read_to_string(&pths.gitignore_file)?;
        let text = gitignore_content
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with('#'))
            .collect::<Vec<&str>>();

        let has_csmod = text.iter().any(|l| *l == "cs_modules" || *l == "/cs_modules");
        let has_prj = text.iter().any(|l| *l == ".config.toml");

        if !has_csmod && pths.modules_folder.exists() {
            log_message(
                LogMessageType::Warning(
                    "The cs_modules directory exists in this project. Adding it to .gitignore".to_string()
                ),
                Some("VALIDATE"),
                true
            );

            let mut gitig = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&pths.gitignore_file)?;

            writeln!(gitig, "cs_modules")?;
        }

        if !has_prj && pths.project_info_file.exists() {
            log_message(
                LogMessageType::Error(
                    "The .config.toml file exists in this project but not in .gitignore. Adding it to .gitignore".to_string()
                ),
                Some("VALIDATE"),
                true
            );

            let mut gitig = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&pths.gitignore_file)?;

            writeln!(gitig, ".config.toml")?;
        }
    }

    log_message(
        LogMessageType::Info("The project is in healthy status".to_string()),
        Some("VALIDATE"),
        true
    );

    Ok(())
}

pub fn take_project(project: &str) -> Result<()> {
    log_message(LogMessageType::Info("Check remote registry index".to_string()), Some("TAKE"), true);
    let remote_registry = RemoteRegistry::new(REMOTE_PREGISTRY_INDEX, REMOTE_PREGISTRY);
    remote_registry.fetch_and_get(project)?;
    log_message(LogMessageType::Info(format!("Download {} project", colored_name!(project))), Some("TAKE"), true);
    remote_registry.download_from_main_source(Path::new(project).to_path_buf())?;
    log_message(LogMessageType::Info("Project is now available. Build and join!".to_string()), Some("TAKE"), true);

    Ok(())
}

#[cfg(test)]
mod risset_args_tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> { v.iter().map(|x| x.to_string()).collect() }

    #[test]
    fn split_global_options_and_subcommand() {
        let (g, cmd, rest) = split_risset_args(&s(&["--debug", "--user-plugins-path", "/tmp/p", "install", "--force", "klib"]));
        assert_eq!(g, s(&["--debug", "--user-plugins-path", "/tmp/p"]));
        assert_eq!(cmd.as_deref(), Some("install"));
        assert_eq!(rest, s(&["--force", "klib"]));
    }

    #[test]
    fn split_without_subcommand() {
        let (g, cmd, rest) = split_risset_args(&s(&["--version"]));
        assert_eq!(g, s(&["--version"]));
        assert!(cmd.is_none());
        assert!(rest.is_empty());
    }

    #[test]
    fn glob_matching() {
        assert!(glob_match("klib", "klib"));
        assert!(!glob_match("klib", "klib2"));
        assert!(glob_match("k*", "klib"));
        assert!(glob_match("?lib", "klib"));
        assert!(glob_match("[kp]lib", "plib"));
        assert!(!glob_match("[!kp]lib", "plib"));
        assert!(!glob_match("k*", "else"));
        assert!(glob_match("a.b", "a.b"));
        assert!(!glob_match("a.*", "abc"));
    }
}
