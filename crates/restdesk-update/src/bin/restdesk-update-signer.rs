//! 更新元数据签发与校验命令行工具（仅在发布流程使用）。
//!
//! 环境变量 `RUSTDESK_UPDATE_ED25519_SEED` 提供 32 字节 Ed25519 签名种子的
//! 规范 Base64 文本。签名种子不写入仓库，CI 通过 GitHub Actions Secret 注入。

use restdesk_update::{
    RELEASE_BASE_URL, TRUSTED_UPDATE_PUBLIC_KEY, UPDATE_SEED_ENV, UpdateArtifact, UpdateResult,
    VerificationRequirements, WINDOWS_X64_EXE, artifact_from_path, build_metadata, encode_base64,
    public_key_bytes, signing_key_from_seed_base64, stable_json, validate_release_base_url,
    verify_local_artifacts, verify_update_metadata_with_key,
};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("错误：{err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> UpdateResult<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some((command, rest)) = args.split_first() else {
        return Err(usage());
    };
    match command.as_str() {
        "sign" => command_sign(rest),
        "verify" => command_verify(rest),
        "check-key" => command_check_key(rest),
        "public-key" => command_public_key(rest),
        "-h" | "--help" => {
            println!("{}", usage());
            Ok(())
        }
        other => Err(format!("未知命令：{other}\n{}", usage())),
    }
}

fn usage() -> String {
    "用法：
  restdesk-update-signer sign --artifact <platform> <arch> <format> <文件> [--artifact ...]
      --version <版本> --release-id <标签> --release-base-url <URL> --published-at <RFC3339>
      --metadata-out <元数据文件> --signature-out <签名文件>
  restdesk-update-signer verify --metadata <元数据文件> --signature <签名文件>
      --artifact <文件> [--artifact ...] --version <版本> --release-id <标签>
      --release-base-url <URL>
  restdesk-update-signer check-key
  restdesk-update-signer public-key"
        .to_string()
}

fn seed_from_env() -> UpdateResult<String> {
    match env::var(UPDATE_SEED_ENV) {
        Ok(value) if !value.is_empty() => Ok(value),
        _ => Err(format!("缺少环境变量 {UPDATE_SEED_ENV}")),
    }
}

fn command_public_key(args: &[String]) -> UpdateResult<()> {
    if !args.is_empty() {
        return Err(usage());
    }
    let signing_key = signing_key_from_seed_base64(&seed_from_env()?)?;
    println!("{}", encode_base64(&public_key_bytes(&signing_key)));
    Ok(())
}

fn command_check_key(args: &[String]) -> UpdateResult<()> {
    if !args.is_empty() {
        return Err(usage());
    }
    let signing_key = signing_key_from_seed_base64(&seed_from_env()?)?;
    if public_key_bytes(&signing_key) != TRUSTED_UPDATE_PUBLIC_KEY {
        return Err(format!(
            "{UPDATE_SEED_ENV} 派生的公钥与程序内嵌更新验签公钥不一致"
        ));
    }
    println!("更新签名密钥与内嵌公钥一致");
    Ok(())
}

struct SignArgs {
    artifacts: Vec<(String, String, String, PathBuf)>,
    version: String,
    release_id: String,
    release_base_url: String,
    published_at: String,
    metadata_out: PathBuf,
    signature_out: PathBuf,
}

fn parse_sign_args(args: &[String]) -> UpdateResult<SignArgs> {
    let mut artifacts = Vec::new();
    let mut version = None;
    let mut release_id = None;
    let mut release_base_url = None;
    let mut published_at = None;
    let mut metadata_out = None;
    let mut signature_out = None;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let mut next_value = |name: &str| -> UpdateResult<String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| format!("{name} 缺少参数值"))
        };
        match flag {
            "--artifact" => {
                if index + 4 >= args.len() {
                    return Err("--artifact 需要依次提供 platform arch format 文件路径".to_string());
                }
                let platform = args[index + 1].clone();
                let arch = args[index + 2].clone();
                let format = args[index + 3].clone();
                let path = PathBuf::from(&args[index + 4]);
                index += 4;
                artifacts.push((platform, arch, format, path));
            }
            "--version" => version = Some(next_value("--version")?),
            "--release-id" => release_id = Some(next_value("--release-id")?),
            "--release-base-url" => release_base_url = Some(next_value("--release-base-url")?),
            "--published-at" => published_at = Some(next_value("--published-at")?),
            "--metadata-out" => metadata_out = Some(PathBuf::from(next_value("--metadata-out")?)),
            "--signature-out" => {
                signature_out = Some(PathBuf::from(next_value("--signature-out")?))
            }
            other => return Err(format!("未知参数：{other}\n{}", usage())),
        }
        index += 1;
    }
    Ok(SignArgs {
        artifacts,
        version: version.ok_or_else(|| "缺少 --version".to_string())?,
        release_id: release_id.ok_or_else(|| "缺少 --release-id".to_string())?,
        release_base_url: release_base_url.unwrap_or_else(|| RELEASE_BASE_URL.to_string()),
        published_at: published_at.ok_or_else(|| "缺少 --published-at".to_string())?,
        metadata_out: metadata_out.ok_or_else(|| "缺少 --metadata-out".to_string())?,
        signature_out: signature_out.ok_or_else(|| "缺少 --signature-out".to_string())?,
    })
}

fn write_parent_dir(path: &Path) -> UpdateResult<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录失败 {}：{e}", parent.display()))?;
    }
    Ok(())
}

fn command_sign(args: &[String]) -> UpdateResult<()> {
    let args = parse_sign_args(args)?;
    if args.metadata_out == args.signature_out {
        return Err("元数据输出文件与签名输出文件不能相同".to_string());
    }
    validate_release_base_url(&args.release_base_url)?;
    if args.artifacts.is_empty() {
        return Err("至少需要一个 --artifact".to_string());
    }
    let signing_key = signing_key_from_seed_base64(&seed_from_env()?)?;
    if public_key_bytes(&signing_key) != TRUSTED_UPDATE_PUBLIC_KEY {
        return Err(format!(
            "{UPDATE_SEED_ENV} 派生的公钥与程序内嵌更新验签公钥不一致"
        ));
    }
    let artifacts = args
        .artifacts
        .iter()
        .map(|(platform, arch, format, path)| {
            artifact_from_path(
                platform,
                arch,
                format,
                path,
                &args.release_base_url,
                &args.release_id,
            )
        })
        .collect::<UpdateResult<Vec<UpdateArtifact>>>()?;
    let metadata = build_metadata(
        &args.release_base_url,
        &args.release_id,
        &args.version,
        &args.published_at,
        artifacts,
    )?;
    let metadata_bytes = stable_json(&metadata)?;
    let signature = restdesk_update::sign_metadata_bytes(&metadata_bytes, &signing_key);
    let signature_bytes = stable_json(&signature)?;
    write_parent_dir(&args.metadata_out)?;
    write_parent_dir(&args.signature_out)?;
    fs::write(&args.metadata_out, &metadata_bytes).map_err(|e| format!("写入元数据失败：{e}"))?;
    fs::write(&args.signature_out, &signature_bytes).map_err(|e| format!("写入签名失败：{e}"))?;
    println!(
        "已生成签名更新元数据：{}、{}",
        args.metadata_out.display(),
        args.signature_out.display()
    );
    Ok(())
}

struct VerifyArgs {
    metadata: PathBuf,
    signature: PathBuf,
    artifacts: Vec<PathBuf>,
    version: String,
    release_id: String,
    release_base_url: String,
}

fn parse_verify_args(args: &[String]) -> UpdateResult<VerifyArgs> {
    let mut metadata = None;
    let mut signature = None;
    let mut artifacts = Vec::new();
    let mut version = None;
    let mut release_id = None;
    let mut release_base_url = None;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let mut next_value = |name: &str| -> UpdateResult<String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| format!("{name} 缺少参数值"))
        };
        match flag {
            "--metadata" => metadata = Some(PathBuf::from(next_value("--metadata")?)),
            "--signature" => signature = Some(PathBuf::from(next_value("--signature")?)),
            "--artifact" => artifacts.push(PathBuf::from(next_value("--artifact")?)),
            "--version" => version = Some(next_value("--version")?),
            "--release-id" => release_id = Some(next_value("--release-id")?),
            "--release-base-url" => release_base_url = Some(next_value("--release-base-url")?),
            other => return Err(format!("未知参数：{other}\n{}", usage())),
        }
        index += 1;
    }
    Ok(VerifyArgs {
        metadata: metadata.ok_or_else(|| "缺少 --metadata".to_string())?,
        signature: signature.ok_or_else(|| "缺少 --signature".to_string())?,
        artifacts,
        version: version.ok_or_else(|| "缺少 --version".to_string())?,
        release_id: release_id.ok_or_else(|| "缺少 --release-id".to_string())?,
        release_base_url: release_base_url.unwrap_or_else(|| RELEASE_BASE_URL.to_string()),
    })
}

fn command_verify(args: &[String]) -> UpdateResult<()> {
    let args = parse_verify_args(args)?;
    validate_release_base_url(&args.release_base_url)?;
    if args.artifacts.is_empty() {
        return Err("至少需要一个 --artifact".to_string());
    }
    let metadata_bytes = fs::read(&args.metadata)
        .map_err(|e| format!("读取元数据失败 {}：{e}", args.metadata.display()))?;
    let signature_bytes = fs::read(&args.signature)
        .map_err(|e| format!("读取签名失败 {}：{e}", args.signature.display()))?;
    let prefix = format!("{}/{}/", args.release_base_url, args.release_id);
    let requirements = VerificationRequirements {
        expected_version: &args.version,
        expected_release_id: &args.release_id,
        expected_artifact_url_prefix: &prefix,
        artifact: WINDOWS_X64_EXE,
    };
    let document = verify_update_metadata_with_key(
        &metadata_bytes,
        &signature_bytes,
        &requirements,
        &TRUSTED_UPDATE_PUBLIC_KEY,
    )?;
    verify_local_artifacts(&document.metadata, &args.artifacts)?;
    println!(
        "更新元数据验证通过：版本 {}，制品 {}（{} 字节）",
        document.artifact.version, document.artifact.file_name, document.artifact.size
    );
    Ok(())
}
