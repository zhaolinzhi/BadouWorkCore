//! 归档解压：`.tar.bz2`。
//!
//! sherpa-onnx 的运行时与模型包**全平台都是 `.tar.bz2`**（实测没有任何 zip 资产），
//! 所以跨平台一套解压逻辑。
//!
//! ⚠️ 解压必须防 zip-slip：归档里的路径不能逃出目标目录。

use std::path::Path;

use crate::error::LocalAsrError;

/// 把 `.tar.bz2` 解压到 `dest_dir`。
///
/// 归档内的顶层目录会被**剥掉一层** —— sherpa-onnx 的包里都是
/// `<name>/bin/...`、`<name>/model.onnx` 这种结构，解压后希望直接是
/// `bin/...` / `model.onnx`。
///
/// 返回解压后的**顶层条目名**（如 `sherpa-onnx-v2.0.4-osx-x64-shared-no-tts`）。
pub fn extract_tar_bz2(archive_path: &Path, dest_dir: &Path) -> Result<String, LocalAsrError> {
    let file = std::fs::File::open(archive_path).map_err(|e| LocalAsrError::FileIo {
        path: archive_path.display().to_string(),
        source: e,
    })?;
    let decoder = bzip2::read::BzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);

    std::fs::create_dir_all(dest_dir).map_err(|e| LocalAsrError::FileIo {
        path: dest_dir.display().to_string(),
        source: e,
    })?;

    // 剥掉顶层目录：记住它的名字，解压时把路径里的这一段去掉。
    let mut top_level: Option<String> = None;

    for entry in archive.entries().map_err(|e| LocalAsrError::ExtractFailed {
        path: archive_path.display().to_string(),
        reason: e.to_string(),
    })? {
        let mut entry = entry.map_err(|e| LocalAsrError::ExtractFailed {
            path: archive_path.display().to_string(),
            reason: e.to_string(),
        })?;

        let path = entry.path().map_err(|e| LocalAsrError::ExtractFailed {
            path: archive_path.display().to_string(),
            reason: e.to_string(),
        })?;
        let path_str = path.to_string_lossy().replace('\\', "/");

        // 剥掉顶层目录名。
        let relative = match path_str.split_once('/') {
            Some((top, rest)) => {
                if top_level.is_none() {
                    top_level = Some(top.to_owned());
                } else if top_level.as_deref() != Some(top) {
                    // 归档里有多个顶层条目 —— 不剥层，直接按原样解压。
                    top_level = None;
                }
                if top_level.is_some() {
                    rest.to_owned()
                } else {
                    path_str.clone()
                }
            }
            None => path_str.clone(),
        };

        if relative.is_empty() {
            continue;
        }

        // 防 zip-slip：先按分量拒绝 `..` / 绝对路径 —— `Path::starts_with`
        // 对未规范化的 `a/../b` 判定不了，必须在 join 之前拦住。
        {
            use std::path::Component;
            let candidate = Path::new(&relative);
            let escapes = candidate
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)));
            if escapes {
                return Err(LocalAsrError::InvalidRequest(format!(
                    "archive entry escapes target dir: {relative}"
                )));
            }
        }

        let out = dest_dir.join(&relative);
        if !out.starts_with(dest_dir) {
            return Err(LocalAsrError::InvalidRequest(format!(
                "archive entry escapes target dir: {relative}"
            )));
        }

        if entry.header().entry_type().is_dir() {
            std::fs::create_dir_all(&out).map_err(|e| LocalAsrError::FileIo {
                path: out.display().to_string(),
                source: e,
            })?;
            continue;
        }

        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).map_err(|e| LocalAsrError::FileIo {
                path: parent.display().to_string(),
                source: e,
            })?;
        }

        let mut out_file = std::fs::File::create(&out).map_err(|e| LocalAsrError::FileIo {
            path: out.display().to_string(),
            source: e,
        })?;
        std::io::copy(&mut entry, &mut out_file).map_err(|e| LocalAsrError::FileIo {
            path: out.display().to_string(),
            source: e,
        })?;

        // 符号链接直接跳过 —— 运行时包里用不到链接，跳过比处理更安全。
        if entry.header().entry_type().is_symlink() || entry.header().entry_type().is_hard_link() {
            let _ = std::fs::remove_file(&out);
        }
    }

    Ok(top_level.unwrap_or_default())
}

/// 给文件加可执行权限（unix）。入口文件必须是可执行的。
#[cfg(unix)]
pub fn make_executable(path: &Path) -> Result<(), LocalAsrError> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)
        .map_err(|e| LocalAsrError::FileIo {
            path: path.display().to_string(),
            source: e,
        })?
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).map_err(|e| LocalAsrError::FileIo {
        path: path.display().to_string(),
        source: e,
    })
}

#[cfg(not(unix))]
pub fn make_executable(_path: &Path) -> Result<(), LocalAsrError> {
    Ok(())
}

/// 去掉 macOS 的隔离属性。
///
/// 从浏览器 / curl 下载的二进制带 `com.apple.quarantine`，不去掉的话
/// 执行时会被 Gatekeeper 拦（表现为「已下载但转写起不来」）。
#[cfg(target_os = "macos")]
pub fn strip_quarantine(path: &Path) {
    let _ = std::process::Command::new("xattr")
        .args(["-d", "com.apple.quarantine"])
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(not(target_os = "macos"))]
pub fn strip_quarantine(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个 `.tar.bz2` 测试包。
    fn make_archive(dir: &Path, entries: &[(&str, &[u8])]) -> std::path::PathBuf {
        let path = dir.join("test.tar.bz2");
        let file = std::fs::File::create(&path).unwrap();
        let encoder = bzip2::write::BzEncoder::new(file, bzip2::Compression::best());
        let mut builder = tar::Builder::new(encoder);
        for (name, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, *content).unwrap();
        }
        let encoder = builder.into_inner().unwrap();
        encoder.finish().unwrap();
        path
    }

    #[test]
    fn extracts_a_single_top_level_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = make_archive(
            tmp.path(),
            &[("pkg/bin/tool", b"#!/bin/sh"), ("pkg/model.onnx", b"weights")],
        );
        let dest = tmp.path().join("out");
        let top = extract_tar_bz2(&archive, &dest).unwrap();

        assert_eq!(top, "pkg");
        assert_eq!(std::fs::read(dest.join("bin").join("tool")).unwrap(), b"#!/bin/sh");
        assert_eq!(std::fs::read(dest.join("model.onnx")).unwrap(), b"weights");
    }

    /// 造一个路径带 `..` 的恶意归档 —— 不能用 `set_path`（tar crate 会拒绝），
    /// 直接写 GNU header 的 name 字段。
    fn make_escaping_archive(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("evil.tar.bz2");
        let file = std::fs::File::create(&path).unwrap();
        let encoder = bzip2::write::BzEncoder::new(file, bzip2::Compression::best());
        let mut builder = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        {
            let raw = header.as_gnu_mut().unwrap();
            let name = b"../../evil.sh";
            raw.name[..name.len()].copy_from_slice(name);
        }
        header.set_size(3);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, &b"bad"[..]).unwrap();
        builder.into_inner().unwrap().finish().unwrap();
        path
    }

    #[test]
    fn an_entry_escaping_the_target_dir_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = make_escaping_archive(tmp.path());
        let dest = tmp.path().join("out");
        let err = extract_tar_bz2(&archive, &dest).expect_err("zip-slip must be rejected");
        assert!(
            matches!(
                err,
                LocalAsrError::InvalidRequest(_) | LocalAsrError::ExtractFailed { .. }
            ),
            "{err:?}"
        );
        // 没有任何文件逃出目标目录。
        assert!(!tmp.path().join("evil.sh").exists());
    }

    #[test]
    fn a_missing_archive_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let err = extract_tar_bz2(&tmp.path().join("nope.tar.bz2"), &tmp.path().join("out"))
            .expect_err("missing archive must fail");
        assert!(matches!(err, LocalAsrError::FileIo { .. }), "{err:?}");
    }
}
