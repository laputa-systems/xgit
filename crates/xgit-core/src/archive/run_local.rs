//! The local `git archive` pipeline, ported from upstream `archive.c`.

use super::*;

use crate::attributes::Direction;

fn parse_pathspec(
    environment: &Environment,
    repository: &Repository,
    cwd_prefix: &[u8],
    paths: &[Vec<u8>],
) -> Result<Pathspec> {
    let arguments: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
    let options = ParseOptions {
        flags: ParseFlags { prefer_cwd: true, ..ParseFlags::default() },
        globals: pathspec::Global::from_environment(environment)?,
        prefix: if cwd_prefix.is_empty() { None } else { Some(cwd_prefix) },
        work_tree: repository.work_tree.as_deref(),
        git_dir: Some(repository.git_dir.as_path()),
    };
    let mut parsed = Pathspec::parse_with_attrs(&options, Magic::NONE, &arguments)?;
    parsed.recursive = true;
    Ok(parsed)
}

fn path_exists(
    environment: &Environment,
    repository: &Repository,
    odb: &Odb,
    tree_oid: &Oid,
    cwd_prefix: &[u8],
    path: &[u8],
    attrs: Option<crate::pathspec::AttrLookup<'_>>,
    max_depth: i64,
) -> Result<bool> {
    let single = parse_pathspec(environment, repository, cwd_prefix, &[path.to_vec()])?;
    if !cwd_prefix.is_empty() {
        tree::read_tree_with_attrs(
            odb,
            tree_oid,
            &single,
            attrs,
            max_depth,
            &mut |entry, _base, full_path| {
                if entry.mode.is_directory() {
                    return Ok(Visit::Recurse);
                }
                let rel = relative_path(full_path, cwd_prefix);
                if rel.starts_with(b"../") {
                    return Err(Error::fatal(
                        [b"pathspec '".as_slice(), path, b"' matches files outside the current directory"].concat(),
                    ));
                }
                Ok(Visit::Skip)
            },
        )?;
    }
    let mut found = false;
    tree::read_tree_with_attrs(odb, tree_oid, &single, attrs, max_depth, &mut |entry, _base, full_path| {
        if entry.mode.is_directory() {
            if single.matches_with_attrs(full_path, true, attrs)? {
                found = true;
                return Ok(Visit::Skip);
            }
            return Ok(Visit::Recurse);
        }
        found = true;
        Ok(Visit::Skip)
    })?;
    Ok(found)
}

fn build_tree_index(odb: &Odb, tree_oid: &Oid, hash: crate::oid::HashKind, max_depth: i64) -> Result<Index> {
    let mut entries: Vec<(Vec<u8>, Mode, Oid)> = Vec::new();
    let empty = Pathspec::default();
    tree::read_tree(odb, tree_oid, &empty, max_depth, &mut |entry, _base, full_path| {
        if entry.mode.is_directory() {
            return Ok(Visit::Recurse);
        }
        entries.push((full_path.to_vec(), entry.mode, entry.oid));
        Ok(Visit::Skip)
    })?;
    let mut data = Vec::new();
    data.extend_from_slice(b"DIRC");
    data.extend_from_slice(&2u32.to_be_bytes());
    data.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    let fixed = 40 + hash.raw_len() + 2;
    for (path, mode, oid) in &entries {
        data.extend_from_slice(&[0u8; 24]);
        data.extend_from_slice(&u32::from(mode.bits()).to_be_bytes());
        data.extend_from_slice(&[0u8; 12]);
        data.extend_from_slice(oid.as_raw());
        let flags = u16::try_from(path.len().min(0xfff)).unwrap_or(0xfff);
        data.extend_from_slice(&flags.to_be_bytes());
        data.extend_from_slice(path);
        data.push(0);
        let mut pad = (fixed + path.len() + 1) % 8;
        if pad != 0 {
            pad = 8 - pad;
            data.extend(std::iter::repeat_n(0u8, pad));
        }
    }
    let mut hasher = hash.hasher();
    hasher.update(&data);
    let checksum = hasher.finish().map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))?;
    data.extend_from_slice(checksum.as_raw());
    Index::parse(Path::new("archive-index"), &data, hash, &Notices::default())
}

fn commit_message(data: &[u8], hash: crate::oid::HashKind) -> Vec<u8> {
    crate::commit_object::Commit::parse(data, hash).map(|commit| commit.message).unwrap_or_default()
}

fn load_diff_binary(config: &Config) -> Result<HashMap<Vec<u8>, Option<bool>>> {
    let mut map = HashMap::new();
    for entry in config.entries() {
        let Some(rest) = entry.key.strip_prefix(b"diff.") else { continue };
        let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
        let (name, kind) = (&rest[..dot], &rest[dot + 1..]);
        if name.is_empty() || kind != b"binary" {
            continue;
        }
        let parsed = match entry.value.as_deref() {
            Some(value) if value.eq_ignore_ascii_case(b"auto") => None,
            _ => Some(entry.flag()?),
        };
        map.insert(name.to_vec(), parsed);
    }
    Ok(map)
}

fn write_archive_entries(
    context: &mut EntryContext<'_, '_>,
    backend: &mut Backend<'_>,
    tree_oid: &Oid,
    pathspec: &Pathspec,
    max_depth: i64,
) -> Result<()> {
    let base = context.base.to_vec();
    if !base.is_empty() && base.last() == Some(&b'/') {
        let mut len = base.len();
        while len > 1 && base[len - 2] == b'/' {
            len -= 1;
        }
        if context.verbose {
            let mut line = base[..len].to_vec();
            line.push(b'\n');
            let _ = io::stderr().lock().write_all(&line);
        }
        backend.write_entry(tree_oid, &base[..len], Mode::DIRECTORY, None, None, 0, None)?;
    }
    let mut queued: Vec<QueuedDir> = Vec::new();
    let attrs = Some(crate::pathspec::AttrLookup {
        attributes: context.attributes,
        sources: context.sources,
    });
    tree::read_tree_with_attrs(
        context.odb,
        tree_oid,
        pathspec,
        attrs,
        max_depth,
        &mut |entry, parent_base, full_path| {
            while let Some(top) = queued.last() {
                let mut with_slash = top.path.clone();
                with_slash.push(b'/');
                if parent_base.starts_with(&with_slash) {
                    break;
                }
                queued.pop();
            }
            if entry.mode.is_directory() {
                let mut attr_path = full_path.to_vec();
                attr_path.push(b'/');
                let values = context.attributes.get(context.sources, &attr_path)?;
                if values.get(b"export-ignore".as_slice()) == Some(&Value::True) {
                    return Ok(Visit::Skip);
                }
                queued.push(QueuedDir { oid: entry.oid, path: full_path.to_vec() });
                return Ok(Visit::Recurse);
            }
            let dirs = std::mem::take(&mut queued);
            for dir in dirs {
                write_tree_entry(context, backend, &dir.oid, &dir.path, Mode::DIRECTORY)?;
            }
            write_tree_entry(context, backend, &entry.oid, full_path, entry.mode)?;
            Ok(Visit::Skip)
        },
    )?;
    Ok(())
}

pub fn write_local(
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    cwd_prefix: Vec<u8>,
    request: &Request,
    sink: &mut dyn io::Write,
) -> Result<()> {
    let config = &repository.config;
    let (archivers, tar_umask) = load_archivers(config)?;
    if request.is_remote {
        for extra in &request.extras {
            if matches!(extra, ExtraOption::File { .. }) {
                return Err(Error::fatal("options '--add-file' and '--remote' cannot be used together"));
            }
        }
    }
    let mut extras = prepare_extras(request, &cwd_prefix)?;
    let (archiver, compression_level) = select_archiver(&archivers, request)?;
    let treeish = request
        .treeish
        .as_deref()
        .ok_or_else(|| Error::fatal("must specify tree-ish"))?;
    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, environment, directory, &refs)?;
    let names = ObjectNames::new(repository, environment, directory, &refs, &odb);
    if request.is_remote
        && !config.flag("uploadarchive.allowunreachable")?.unwrap_or(false)
    {
        let end = treeish.iter().position(|&byte| byte == b':').unwrap_or(treeish.len());
        let reference = &treeish[..end];
        if names.dwim_ref(reference)?.is_empty() {
            let mut text = b"no such ref: ".to_vec();
            text.extend_from_slice(reference);
            return Err(Error::fatal(text));
        }
    }
    let refname = names.dwim_ref(treeish)?.into_iter().next().map(|(name, _)| name);
    let oid = match names.resolve(treeish, &NameOptions::default())? {
        Answer::Found(named) => named.oid,
        _ => return Err(Error::fatal([b"not a valid object name: ".as_slice(), treeish].concat())),
    };
    let commit_data = match odb.peel_tags(&oid)? {
        Some((peeled, object)) if object.kind == ObjectKind::Commit => {
            let headers = Headers::parse(&peeled, &object.data)?;
            let message = commit_message(&object.data, odb.hash());
            Some(CommitData { oid: peeled, headers, message })
        }
        _ => None,
    };
    let commit_oid = commit_data.as_ref().map(|commit| commit.oid);
    let mut archive_time = match &commit_data {
        Some(commit) => commit.headers.date,
        None => date::current_time(),
    };
    if let Some(mtime) = &request.mtime {
        archive_time = date::approxidate(mtime, date::current_time());
    }
    let tree_oid = match odb.read_peeled(&oid, ObjectKind::Tree)? {
        Some((tree, _)) => tree,
        None => {
            return Err(Error::fatal(
                [b"not a tree object: ".as_slice(), oid.to_string().as_bytes()].concat(),
            ));
        }
    };
    let max_depth = config.integer("core.maxtreedepth")?.unwrap_or(DEFAULT_MAX_TREE_DEPTH);
    let index = if request.worktree_attributes {
        let index_path = Index::path(repository, environment, directory);
        Index::read(&index_path, odb.hash(), odb.notices())?
    } else {
        build_tree_index(&odb, &tree_oid, odb.hash(), max_depth)?
    };
    let mut attributes = Attributes::load(
        environment,
        config,
        repository.work_tree.as_deref(),
        Some(&repository.common_dir),
    )?;
    if !request.worktree_attributes {
        attributes.set_direction(Direction::Index);
    }
    let converter = Converter::load(environment, config, Some(repository), odb.notices())?;
    let diff_binary = load_diff_binary(config)?;
    let sources = Sources { repository: Some(repository), odb: Some(&odb), index: Some(&index) };
    let pathspec = parse_pathspec(environment, repository, &cwd_prefix, &request.paths)?;
    let attrs = Some(crate::pathspec::AttrLookup { attributes: &attributes, sources });
    for path in &request.paths {
        if path.is_empty() {
            continue;
        }
        if !path_exists(
            environment,
            repository,
            &odb,
            &tree_oid,
            &cwd_prefix,
            path,
            attrs,
            max_depth,
        )? {
            return Err(Error::fatal(
                [b"pathspec '".as_slice(), path.as_slice(), b"' did not match any files"].concat(),
            ));
        }
    }
    let base = request.prefix.clone().unwrap_or_default();
    let big_file_threshold = config.big_file_threshold()?;
    let mut subst = Subst { odb: &odb, refs: &refs, describe_remaining: 1 };
    let pipe: Box<dyn Output + '_> = match &archiver.kind {
        ArchiverKind::Filter { command: Some(command) }
            if command.as_slice() == INTERNAL_GZIP_COMMAND =>
        {
            Box::new(tar::GzipOutput::new(Box::new(RawOutput::new(sink)), compression_level)?)
        }
        ArchiverKind::Filter { command: Some(command) } => Box::new(FilterOutput {
            sink: Box::new(RawOutput::new(sink)),
            environment: environment.clone(),
            command: command.clone(),
            level: compression_level,
            buffer: Vec::new(),
        }),
        _ => Box::new(RawOutput::new(sink)),
    };
    let mut backend = match &archiver.kind {
        ArchiverKind::Zip => {
            Backend::Zip(ZipArchive::new(pipe, archive_time, compression_level)?)
        }
        _ => Backend::Tar(TarArchive::new(pipe, tar_umask, archive_time, commit_oid)?),
    };
    let mut context = EntryContext {
        odb: &odb,
        attributes: &attributes,
        converter: &converter,
        sources,
        base: &base,
        cwd_prefix: &cwd_prefix,
        verbose: request.verbose,
        commit_oid,
        tree_oid,
        refname,
        commit: commit_data.as_ref(),
        subst: &mut subst,
        diff_binary: &diff_binary,
        big_file_threshold,
    };
    write_archive_entries(&mut context, &mut backend, &tree_oid, &pathspec, max_depth)?;
    for (index, extra) in extras.iter_mut().enumerate() {
        write_extra(&mut context, &mut backend, index, extra)?;
    }
    backend.finish(commit_oid)?;
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    let _ = refs.notices().write_to(&mut io::stderr().lock());
    Ok(())
}
