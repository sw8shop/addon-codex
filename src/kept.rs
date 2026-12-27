//! The files of the conversations in the project. Each folder and file below the project opens without following a
//! link, so that they stay in the project.

use anyhow::{Context, Result, bail};
use std::{
    fs::File,
    io::{self, ErrorKind, Write},
    path::Path,
};
use sw8_platform::folder::{Folder, Kind};

/// The project itself may lie behind a link of the user.
fn folder(path: &Path, make: bool) -> Result<Folder> {
    let own = path.ancestors().position(|dir| dir.ends_with(".sw8shop")).unwrap_or(1);
    let project = path.ancestors().nth(own + 1).context("no project folder")?;
    let mut folder = Folder::open(project)?;
    for name in path.strip_prefix(project)? {
        let name = name.to_str().context("the folder is not UTF-8")?;
        if make && let Err(e) = folder.make(name).or_else(ignore(ErrorKind::AlreadyExists)) {
            return Err(e).with_context(|| path.display().to_string());
        }
        folder = folder.folder(name).with_context(|| path.display().to_string())?;
    }
    Ok(folder)
}

fn ignore(kind: ErrorKind) -> impl FnOnce(io::Error) -> io::Result<()> {
    move |e| if e.kind() == kind { Ok(()) } else { Err(e) }
}

fn at(path: &Path) -> Result<(Folder, &str)> {
    let name = path.file_name().and_then(|name| name.to_str()).context("no file name")?;
    Ok((folder(path.parent().context("no folder")?, false)?, name))
}

pub fn make(path: &Path) -> Result<()> {
    folder(path, true).map(drop)
}

/// Writes a new file and puts it in the place of the old one.
pub fn replace(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    let (folder, name) = at(path)?;
    let new = format!(".sw8shop-new-{}", uuid::Uuid::new_v4());
    let mut file = folder.create(&new, None)?;
    write(&mut file)
        .and_then(|()| Ok(folder.rename(&new, name, true)?))
        .inspect_err(|_| drop(folder.remove(&new)))
}

/// For reading. An error of the kind `NotFound` when it does not exist.
pub fn open(path: &Path) -> Result<File> {
    let (folder, name) = at(path)?;
    let (file, info) = folder.file(name).with_context(|| path.display().to_string())?;
    if info.kind != Kind::File {
        bail!("{} is no file", path.display());
    }
    Ok(file)
}

pub fn missing(e: &anyhow::Error) -> bool {
    e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == ErrorKind::NotFound)
}

pub fn read(path: &Path) -> Result<String> {
    Ok(io::read_to_string(open(path)?)?)
}

#[cfg(unix)]
pub fn append(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::{fs::OpenOptions, os::unix::fs::MetadataExt};
    let (folder, name) = at(path)?;
    folder.create(name, None).map(drop).or_else(ignore(ErrorKind::AlreadyExists))?;
    let there = open(path)?.metadata()?;
    // With `read` too, a pipe in its place does not wait for its other end.
    let mut file = OpenOptions::new().read(true).append(true).open(path)?;
    let found = file.metadata()?;
    // The path can lead through a link by now. Then this is another file, and nothing is written yet.
    if (there.dev(), there.ino()) != (found.dev(), found.ino()) {
        bail!("{} changed meanwhile", path.display());
    }
    Ok(file.write_all(bytes)?)
}

/// std cannot tell on Windows if two open files are the same one, so this writes the file anew.
#[cfg(windows)]
pub fn append(path: &Path, bytes: &[u8]) -> Result<()> {
    let (folder, name) = at(path)?;
    // The program of a call adds to the same file.
    let _lock = folder.lock()?;
    let old = match folder.info(name) {
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        _ => Some(open(path)?),
    };
    replace(path, |file| {
        if let Some(mut old) = old {
            io::copy(&mut old, file)?;
        }
        Ok(file.write_all(bytes)?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_file_grows_and_is_replaced() {
        let home = std::env::temp_dir().join(format!("sw8-kept-{}", uuid::Uuid::new_v4()));
        let folder = home.join(".sw8shop/data/codex/conversations");
        fs::create_dir(&home).unwrap();
        let file = folder.join("x.tools");
        assert!(missing(&open(&file).unwrap_err()));
        make(&folder).unwrap();
        make(&folder).unwrap();
        append(&file, b"a").unwrap();
        append(&file, b"b").unwrap();
        assert_eq!(read(&file).unwrap(), "ab");
        replace(&file, |file| Ok(file.write_all(b"c")?)).unwrap();
        assert!(replace(&file, |_| bail!("half")).is_err());
        assert_eq!((read(&file).unwrap().as_str(), fs::read_dir(&folder).unwrap().count()), ("c", 1));
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn no_link_leads_out_of_the_project() {
        use std::os::unix::fs::symlink;
        let home = std::env::temp_dir().join(format!("sw8-kept-{}", uuid::Uuid::new_v4()));
        let folder = home.join("project/.sw8shop/data/codex/conversations");
        fs::create_dir_all(home.join("project")).unwrap();
        make(&folder).unwrap();
        let (outside, file) = (home.join("outside"), folder.join("x.name"));
        fs::write(&outside, "mine").unwrap();
        let write = |path: &Path| replace(path, |file| Ok(file.write_all(b"new")?));

        symlink(&outside, &file).unwrap();
        assert!(append(&file, b"x").is_err() && open(&file).is_err());
        write(&file).unwrap();
        assert!(file.symlink_metadata().unwrap().is_file());
        // Also one that leads to nothing yet.
        symlink(home.join("later"), folder.join("y")).unwrap();
        assert!(append(&folder.join("y"), b"x").is_err() && !home.join("later").exists());

        for part in ["project/.sw8shop/data/codex/conversations", "project/.sw8shop/data", "project/.sw8shop"]
        {
            let (dir, moved) = (home.join(part), home.join("moved"));
            fs::rename(&dir, &moved).unwrap();
            symlink(&moved, &dir).unwrap();
            assert!(
                write(&file).is_err() && append(&file, b"x").is_err() && make(&folder).is_err(),
                "{part}"
            );
            fs::remove_file(&dir).unwrap();
            fs::rename(&moved, &dir).unwrap();
        }
        assert_eq!((read(&file).unwrap().as_str(), read(&outside).is_err()), ("new", false));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "mine");
        fs::remove_dir_all(home).unwrap();
    }
}
