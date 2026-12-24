use serde_json::Value;
use std::{fs,ptr::null_mut};
use windows_sys::Win32::Security::Cryptography::{BCryptCloseAlgorithmProvider,BCryptHash,BCryptOpenAlgorithmProvider,BCRYPT_ALG_HANDLE,BCRYPT_SHA256_ALGORITHM};

pub const REPOSITORY: &str = "zzygentleman/Codex-Context-Hub";
pub const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/zzygentleman/Codex-Context-Hub/releases/latest";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u64, pub u64, pub u64);

pub fn parse_version(value: &str) -> Option<Version> {
    let value = value.trim().trim_start_matches(['v', 'V']);
    let value = value.split(['-', '+']).next()?;
    let mut parts = value.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() { return None; }
    Some(Version(major, minor, patch))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub api_url: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag: String,
    pub title: String,
    pub notes: String,
    pub page_url: String,
    pub exe: Option<ReleaseAsset>,
    pub checksum: Option<ReleaseAsset>,
}

impl ReleaseInfo {
    pub fn installable(&self) -> bool { self.exe.is_some() && self.checksum.is_some() }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate { current: String, latest: String },
    Available(ReleaseInfo),
    Downloading { version: String, received: u64, total: u64, percent: u8 },
    Verifying { version: String },
    Ready { version: String },
    Failed { message: String, release: Option<ReleaseInfo> },
}

impl UpdateState {
    #[cfg(test)]
    pub fn release(&self) -> Option<&ReleaseInfo> {
        match self { Self::Available(release)=>Some(release), Self::Failed{release:Some(release),..}=>Some(release), _=>None }
    }

    pub fn has_new(&self) -> bool { matches!(self,Self::Available(_)) }
    pub fn is_busy(&self) -> bool { matches!(self,Self::Checking|Self::Downloading{..}|Self::Verifying{..}|Self::Ready{..}) }
}

pub fn valid_asset_url(url:&str)->bool {
    url.starts_with(&format!("https://api.github.com/repos/{REPOSITORY}/releases/assets/"))
}

fn asset_from(value: &Value) -> Option<ReleaseAsset> {
    Some(ReleaseAsset{name:value["name"].as_str()?.to_string(),url:value["browser_download_url"].as_str()?.to_string(),api_url:value["url"].as_str()?.to_string(),size:value["size"].as_u64().unwrap_or(0)})
}

pub fn parse_release_info(body:&str)->Result<ReleaseInfo,String> {
    let root=serde_json::from_str::<Value>(body).map_err(|_|"GitHub 返回了无法解析的 Release 数据".to_string())?;
    if root["draft"].as_bool().unwrap_or(false) || root["prerelease"].as_bool().unwrap_or(false) { return Err("最新发布不是正式版本".into()); }
    let tag=root["tag_name"].as_str().ok_or("Release 缺少标签")?.to_string();
    let version=tag.trim_start_matches(['v','V']).to_string();
    parse_version(&version).ok_or("Release 版本号无效")?;
    let title=root["name"].as_str().filter(|value|!value.is_empty()).unwrap_or(&version).to_string();
    let notes=root["body"].as_str().unwrap_or("").to_string();
    let page_url=root["html_url"].as_str().unwrap_or("").to_string();
    let exe_name=format!("CodexContextHub-v{version}.exe");
    let checksum_name=format!("CodexContextHub-v{version}-sha256.txt");
    let assets=root["assets"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let exe=assets.iter().filter_map(asset_from).find(|asset|asset.name==exe_name);
    let checksum=assets.iter().filter_map(asset_from).find(|asset|asset.name==checksum_name);
    Ok(ReleaseInfo{version,tag,title,notes,page_url,exe,checksum})
}

pub fn parse_release(current:&str,body:&str)->Result<UpdateState,String> {
    let release=parse_release_info(body)?; let latest_version=parse_version(&release.version).ok_or("Release 版本号无效")?; let current_version=parse_version(current).ok_or("当前应用版本号无效")?;
    if latest_version<=current_version { return Ok(UpdateState::UpToDate{current:current.to_string(),latest:release.version}); }
    Ok(UpdateState::Available(release))
}

pub fn check_latest(current:&str)->UpdateState {
    match crate::http_get(LATEST_RELEASE_API,None) {
        Some(body)=>parse_release(current,&body).unwrap_or_else(|message|UpdateState::Failed{message,release:None}),
        None=>UpdateState::Failed{message:"无法连接 GitHub 更新服务".into(),release:None},
    }
}

pub fn latest_release_info()->Result<ReleaseInfo,String> {
    let body=crate::http_get(LATEST_RELEASE_API,None).ok_or("无法连接 GitHub 更新服务")?; parse_release_info(&body)
}

pub fn format_release_notes(markdown:&str)->String {
    let mut output=String::new();
    for raw in markdown.lines() {
        let line=raw.trim_end();
        if let Some(title)=line.strip_prefix("### ") { output.push_str(title); output.push_str("\r\n"); }
        else if let Some(title)=line.strip_prefix("## ") { output.push_str(title); output.push_str("\r\n"); }
        else if let Some(title)=line.strip_prefix("# ") { output.push_str(title); output.push_str("\r\n"); }
        else if let Some(item)=line.strip_prefix("- ") { output.push_str("• "); output.push_str(item); output.push_str("\r\n"); }
        else { output.push_str(line); output.push_str("\r\n"); }
    }
    output
}

pub fn expected_sha256(text:&str,filename:&str)->Option<String> {
    for line in text.lines() {
        let mut parts=line.split_whitespace(); let hash=parts.next()?; let name=parts.next().unwrap_or("");
        if name==filename && hash.len()==64 && hash.chars().all(|c|c.is_ascii_hexdigit()) { return Some(hash.to_ascii_lowercase()); }
    }
    None
}

fn sha256_bytes(bytes:&[u8])->Result<[u8;32],String> {
    unsafe {
        let mut algorithm:BCRYPT_ALG_HANDLE=null_mut();
        let status=BCryptOpenAlgorithmProvider(&mut algorithm,BCRYPT_SHA256_ALGORITHM,null_mut(),0);
        if status<0 || algorithm.is_null(){return Err("无法初始化 Windows SHA-256 校验".into());}
        let mut digest=[0u8;32];
        let status=BCryptHash(algorithm,null_mut(),0,bytes.as_ptr(),bytes.len() as u32,digest.as_mut_ptr(),digest.len() as u32);
        BCryptCloseAlgorithmProvider(algorithm,0);
        if status<0{return Err("无法计算更新文件 SHA-256".into());}
        Ok(digest)
    }
}

pub fn sha256_file(path:&std::path::Path)->Result<String,String> {
    let bytes=fs::read(path).map_err(|_|"无法读取已下载的更新文件".to_string())?; let digest=sha256_bytes(&bytes)?;
    Ok(digest.iter().map(|byte|format!("{:02x}",byte)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert!(parse_version("v1.10.0").unwrap()>parse_version("1.9.9").unwrap());
        assert_eq!(parse_version("v1.2"),Some(Version(1,2,0)));
        assert!(parse_version("not-a-version").is_none());
    }

    #[test]
    fn release_requires_exact_exe_and_checksum_assets() {
        let body=r##"{"tag_name":"v1.2.0","name":"1.2.0","body":"# Notes\n- Fix","html_url":"https://example/release","draft":false,"prerelease":false,"assets":[{"name":"CodexContextHub-v1.2.0.exe","url":"https://api.github.com/repos/zzygentleman/Codex-Context-Hub/releases/assets/1","browser_download_url":"https://example/app.exe","size":123},{"name":"CodexContextHub-v1.2.0-sha256.txt","url":"https://api.github.com/repos/zzygentleman/Codex-Context-Hub/releases/assets/2","browser_download_url":"https://example/sha","size":99}]}"##;
        let state=parse_release("1.0.2",body).unwrap();
        let release=state.release().unwrap();
        assert_eq!(release.version,"1.2.0");
        assert_eq!(release.exe.as_ref().unwrap().size,123);
        assert!(valid_asset_url(&release.exe.as_ref().unwrap().api_url));
        assert!(release.installable());
        assert_eq!(format_release_notes(&release.notes),"Notes\r\n• Fix\r\n");
    }

    #[test]
    fn equal_or_older_release_is_not_an_update() {
        let body=r#"{"tag_name":"v1.0.2","name":"1.0.2","body":"","html_url":"","draft":false,"prerelease":false,"assets":[]}"#;
        assert!(matches!(parse_release("1.0.2",body).unwrap(),UpdateState::UpToDate{..}));
    }

    #[test]
    fn missing_update_assets_remains_viewable_but_not_installable() {
        let body=r#"{"tag_name":"v1.1.0","name":"1.1.0","body":"notes","html_url":"https://example","draft":false,"prerelease":false,"assets":[]}"#;
        let state=parse_release("1.0.2",body).unwrap();
        assert!(state.has_new());
        assert!(!state.release().unwrap().installable());
    }

    #[test]
    fn cng_sha256_matches_known_vector() {
        let digest=sha256_bytes(b"abc").unwrap(); let hex:String=digest.iter().map(|byte|format!("{:02x}",byte)).collect();
        assert_eq!(hex,"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn checksum_requires_matching_filename_and_valid_hash() {
        let good="ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  app.exe\n";
        assert_eq!(expected_sha256(good,"app.exe").as_deref(),Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));
        assert!(expected_sha256(good,"other.exe").is_none());
        assert!(expected_sha256("not-a-hash  app.exe","app.exe").is_none());
    }
}
