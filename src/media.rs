//! 微信 4.x 媒体文件（.dat 图片 / 视频）解密。
//!
//! 图片 .dat 常见三种形态：
//!   V2：6 字节魔数 `07 08 56 32 08 07` + AES 长度 + XOR 长度 + 填充 + AES-128-ECB 密文 + 明文 + XOR 密文
//!   V1：旧版 16 字节 XOR 密钥 + 循环 XOR 密文
//!   旧版单字节 XOR

use crate::imagekey::ImageKey;
use aes::cipher::{BlockDecrypt, KeyInit};
use aes::Aes128;
use anyhow::{anyhow, bail, Result};

pub const DAT_MAGIC_V2: &[u8; 6] = b"\x07\x08\x56\x32\x08\x07";
const DAT_MAGIC_V1: &[u8; 6] = b"\x07\x08\x05\x56\x02\x05";
const DAT_MAGIC_V1B: &[u8; 6] = b"\x07\x08\x56\x31\x08\x07";

fn aes128_ecb_decrypt(key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    if key.len() != 16 {
        bail!("AES 密钥长度应为 16 字节");
    }
    if !data.len().is_multiple_of(16) {
        bail!("AES 密文长度不是 16 的倍数");
    }
    let cipher = Aes128::new_from_slice(key).map_err(|_| anyhow!("无效的 AES 密钥"))?;
    let mut out = data.to_vec();
    for chunk in out.chunks_exact_mut(16) {
        let block = aes::cipher::generic_array::GenericArray::from_mut_slice(chunk);
        cipher.decrypt_block(block);
    }
    Ok(out)
}

/// 识别常见图片格式的文件扩展名
pub fn image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("jpg");
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    if bytes.starts_with(b"BM") && bytes.len() >= 14 {
        return Some("bmp");
    }
    None
}

pub fn mime_for_ext(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "mp4" => "video/mp4",
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "silk" => "audio/silk",
        _ => "application/octet-stream",
    }
}

fn strip_trailing_garbage(bytes: Vec<u8>, ext: &str) -> Vec<u8> {
    match ext {
        "jpg" => {
            if bytes.len() > 4 {
                if let Some(pos) = bytes.windows(2).rposition(|w| w == [0xFF, 0xD9]) {
                    let end = pos + 2;
                    if bytes.len() - end <= 64 {
                        return bytes[..end].to_vec();
                    }
                }
            }
            bytes
        }
        "png" => {
            const IEND: &[u8] = b"\x00\x00\x00\x00IEND\xae\x42\x60\x82";
            if let Some(pos) = bytes.windows(IEND.len()).rposition(|w| w == IEND) {
                let end = pos + IEND.len();
                if bytes.len() - end <= 64 {
                    return bytes[..end].to_vec();
                }
            }
            bytes
        }
        "webp" => {
            if bytes.len() >= 8 {
                let size =
                    u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize + 8;
                if size >= 12 && size <= bytes.len() && bytes.len() - size <= 64 {
                    return bytes[..size].to_vec();
                }
            }
            bytes
        }
        _ => bytes,
    }
}

fn decrypt_v2(data: &[u8], key: &ImageKey) -> Result<Vec<u8>> {
    if data.len() < 31 {
        bail!("V2 图片文件过短");
    }
    let aes_size = u32::from_le_bytes([data[6], data[7], data[8], data[9]]) as usize;
    let xor_size = u32::from_le_bytes([data[10], data[11], data[12], data[13]]) as usize;
    let body = &data[15..];
    let aes_blk = (aes_size / 16 + 1) * 16;
    if aes_size == 0 || aes_blk + xor_size > body.len() {
        bail!("V2 长度字段异常");
    }
    let key_bytes = key.aes_key.as_bytes();
    let dec = aes128_ecb_decrypt(key_bytes, &body[..aes_blk])?;
    let mut out = Vec::with_capacity(aes_size + body.len() - aes_blk);
    out.extend_from_slice(&dec[..aes_size.min(dec.len())]);
    let rest = &body[aes_blk..body.len() - xor_size];
    out.extend_from_slice(rest);
    if xor_size > 0 {
        let tail = &body[body.len() - xor_size..];
        for &b in tail {
            out.push(b ^ key.xor_key);
        }
    }
    // 某些文件 padding 不严谨，按魔数再校正一次
    if image_ext(&out).is_none() {
        let mut alt = dec.clone();
        if let Some(&last) = alt.last() {
            let n = last as usize;
            if (1..=16).contains(&n)
                && alt.len() > n
                && alt[alt.len() - n..].iter().all(|&b| b == last)
            {
                alt.truncate(alt.len() - n);
            }
        }
        let mut out2 = alt;
        out2.extend_from_slice(rest);
        if xor_size > 0 {
            let tail = &body[body.len() - xor_size..];
            for &b in tail {
                out2.push(b ^ key.xor_key);
            }
        }
        if image_ext(&out2).is_some() {
            return Ok(out2);
        }
    }
    Ok(out)
}

fn decrypt_v1(data: &[u8]) -> Result<Vec<u8>> {
    if data.len() <= 22 {
        bail!("V1 图片文件过短");
    }
    let key = &data[6..22];
    let body = &data[22..];
    let mut out: Vec<u8> = body
        .iter()
        .enumerate()
        .map(|(i, &b)| b ^ key[i % 16])
        .collect();
    // V1 尾部可能带有 1 字节标识或填充，尝试裁掉
    if image_ext(&out).is_none() && !out.is_empty() {
        out.pop();
    }
    Ok(out)
}

fn derive_single_xor(data: &[u8]) -> Option<u8> {
    if data.len() < 2 {
        return None;
    }
    let n = data.len();
    let k = data[n - 2] ^ 0xFF;
    if data[n - 1] ^ k == 0xD9 {
        return Some(k);
    }
    None
}

fn decrypt_legacy(data: &[u8]) -> Result<Vec<u8>> {
    let mut cands: Vec<u8> = Vec::new();
    if let Some(k) = derive_single_xor(data) {
        cands.push(k);
    }
    for k in [0x88u8, 0x30, 0xFF, 0xE9] {
        if !cands.contains(&k) {
            cands.push(k);
        }
    }
    for k in cands {
        let mut out: Vec<u8> = data.iter().map(|&b| b ^ k).collect();
        if image_ext(&out).is_some() {
            return Ok(out);
        }
        // 老版本可能在尾部带 1 字节校验
        if !out.is_empty() {
            out.pop();
            if image_ext(&out).is_some() {
                return Ok(out);
            }
        }
    }
    bail!("无法识别旧版 .dat 的 XOR 密钥")
}

/// 只做解密/格式化识别，不对 wxgf 做 HEVC 转码（验证图片密钥时无需依赖 ffmpeg）
pub fn decrypt_dat_plain(data: &[u8], key: &ImageKey) -> Result<Vec<u8>> {
    if data.len() < 8 {
        bail!("文件过短，不是有效的 .dat");
    }
    // 未加密的明文图片（部分微信版本直接落盘）
    if image_ext(data).is_some() {
        return Ok(data.to_vec());
    }
    if data.starts_with(DAT_MAGIC_V2) {
        decrypt_v2(data, key)
    } else if data.starts_with(DAT_MAGIC_V1) || data.starts_with(DAT_MAGIC_V1B) {
        decrypt_v1(data)
    } else {
        decrypt_legacy(data)
    }
}

/// 解密一份图片 / 视频 .dat 内容，返回 (明文, 图片扩展名)
pub fn decrypt_dat_bytes(data: &[u8], key: &ImageKey) -> Result<(Vec<u8>, String)> {
    let plain = decrypt_dat_plain(data, key)?;
    if plain.starts_with(b"wxgf") {
        return transcode_wxgf(&plain);
    }
    let ext = image_ext(&plain)
        .ok_or_else(|| anyhow!("解密结果不是受支持的图片格式（密钥可能不匹配）"))?;
    let cleaned = strip_trailing_garbage(plain, ext);
    Ok((cleaned, ext.to_string()))
}

/// 微信 4.x 的 wxgf 图片是 HEVC 帧的私有封装：定位 VPS 起始码后交给 ffmpeg 取首帧转 JPG
fn transcode_wxgf(plain: &[u8]) -> Result<(Vec<u8>, String)> {
    let vps = (0..plain.len().saturating_sub(4))
        .find(|&i| {
            plain[i] == 0
                && plain[i + 1] == 0
                && plain[i + 2] == 1
                && plain[i + 3] == 0x40
                && plain[i + 4] == 0x01
        })
        .ok_or_else(|| anyhow!("wxgf 图片中未找到 HEVC 码流起始码"))?;
    // 先检查 ffmpeg，避免未安装时残留临时 .hevc 文件
    let ffmpeg = find_ffmpeg()
        .ok_or_else(|| anyhow!("wxgf 图片为 HEVC 私有格式，需要本机安装 ffmpeg 才能转码显示"))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let base = std::env::temp_dir().join(format!("wxread_wxgf_{}_{}", std::process::id(), stamp));
    let hevc_path = base.with_extension("hevc");
    let jpg_path = base.with_extension("jpg");
    std::fs::write(&hevc_path, &plain[vps..])?;
    let mut cmd = std::process::Command::new(&ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "hevc",
        "-i",
        hevc_path.to_string_lossy().as_ref(),
        "-frames:v",
        "1",
        "-q:v",
        "2",
        jpg_path.to_string_lossy().as_ref(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let output = match cmd.output() {
        Ok(o) => o,
        Err(e) => {
            let _ = std::fs::remove_file(&hevc_path);
            return Err(anyhow!("启动 ffmpeg 失败: {e}"));
        }
    };
    let _ = std::fs::remove_file(&hevc_path);
    let jpg = std::fs::read(&jpg_path).ok();
    let _ = std::fs::remove_file(&jpg_path);
    if !output.status.success() {
        bail!(
            "wxgf 转码失败: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let jpg = jpg.ok_or_else(|| anyhow!("ffmpeg 未生成 wxgf 预览图"))?;
    if image_ext(&jpg) != Some("jpg") {
        bail!("wxgf 转码结果不是 JPG");
    }
    Ok((jpg, "jpg".to_string()))
}

fn find_ffmpeg() -> Option<std::path::PathBuf> {
    if let Ok(exe) = std::env::var("WXREAD_FFMPEG") {
        let p = std::path::PathBuf::from(exe);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join(if cfg!(windows) {
                "ffmpeg.exe"
            } else {
                "ffmpeg"
            });
            if p.is_file() {
                return Some(p);
            }
        }
    }
    for p in [
        r"C:\ffmpeg\bin\ffmpeg.exe",
        r"C:\Program Files\ffmpeg\bin\ffmpeg.exe",
    ] {
        let p = std::path::PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// 读取 .dat 文件并解密
pub fn decrypt_dat_file(path: &std::path::Path, key: &ImageKey) -> Result<(Vec<u8>, String)> {
    let data = std::fs::read(path).map_err(|e| anyhow!("读取 {} 失败: {e}", path.display()))?;
    decrypt_dat_bytes(&data, key)
}

/// 该 .dat 是否为 V2 格式（只有 V2 需要图片密钥；V1/旧的单字节 XOR 可无密钥解密）
pub fn dat_requires_image_key(path: &std::path::Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 6];
    f.read_exact(&mut head).is_ok() && &head == DAT_MAGIC_V2
}

/// 解密 .dat；key 可用则正常解密，缺失时仍尝试无密钥可解的明文/V1/旧版 XOR 图片
pub fn decrypt_dat_file_with_optional_key(
    path: &std::path::Path,
    key: Option<&ImageKey>,
) -> Result<(Vec<u8>, String)> {
    if let Some(k) = key {
        return decrypt_dat_file(path, k);
    }
    let data = std::fs::read(path).map_err(|e| anyhow!("读取 {} 失败: {e}", path.display()))?;
    let dummy = ImageKey {
        aes_key: "0000000000000000".to_string(),
        xor_key: 0,
        cfg_dword: 0,
        wxid: String::new(),
        updated_at: 0,
        account: String::new(),
    };
    decrypt_dat_bytes(&data, &dummy)
        .map_err(|e| anyhow!("图片为加密格式或图片密钥暂不可用（{e}）；请登录对应微信账号后重试"))
}

/// 用内置的 SILK 解码器（silkdec.exe）把微信 SILK v3 语音转为 WAV（16bit 单声道 24kHz）
pub fn decode_silk_to_wav(silk: &[u8]) -> Result<Vec<u8>> {
    const SILKDEC: &[u8] = include_bytes!("../assets/silkdec.exe");
    let tools_dir = crate::config::state_dir().join("tools");
    std::fs::create_dir_all(&tools_dir)?;
    let exe_path = tools_dir.join("silkdec.exe");
    let need_write = std::fs::metadata(&exe_path)
        .map(|m| m.len() as usize != SILKDEC.len())
        .unwrap_or(true);
    if need_write {
        std::fs::write(&exe_path, SILKDEC)?;
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let base = std::env::temp_dir().join(format!("wxread_silk_{}_{}", std::process::id(), stamp));
    let silk_path = base.with_extension("silk");
    let pcm_path = base.with_extension("pcm");
    std::fs::write(&silk_path, silk)?;
    let mut cmd = std::process::Command::new(&exe_path);
    cmd.args([
        silk_path.to_string_lossy().as_ref(),
        pcm_path.to_string_lossy().as_ref(),
        "24000",
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = cmd.output();
    let _ = std::fs::remove_file(&silk_path);
    let status_res = output.map_err(|e| anyhow!("启动 SILK 解码器失败: {e}")); // 先读取结果再清理
    let pcm = std::fs::read(&pcm_path).ok();
    let _ = std::fs::remove_file(&pcm_path);
    let output = status_res?;
    if !output.status.success() {
        bail!(
            "SILK 解码失败: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let pcm = pcm.ok_or_else(|| anyhow!("SILK 解码未产生音频数据"))?;
    if pcm.is_empty() {
        bail!("SILK 解码结果为空");
    }
    Ok(wav_from_pcm16(&pcm, 24000, 1))
}

/// 为 16bit PCM 添加标准 WAV 头
pub fn wav_from_pcm16(pcm: &[u8], rate: u32, channels: u16) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let byte_rate = rate * channels as u32 * 2;
    let block_align = channels * 2;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// 取某条语音消息并解码为 WAV
pub fn voice_wav_for_message(
    wx: &mut crate::wechat::WeChat,
    chat_username: &str,
    msg: &crate::wechat::Message,
) -> Result<Vec<u8>> {
    let silk = wx
        .voice_data(chat_username, msg.local_id, msg.create_time)?
        .ok_or_else(|| anyhow!("未在 media_*.db 的 VoiceInfo 中找到该语音（可能已过期未同步）"))?;
    decode_silk_to_wav(&silk)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_key() -> ImageKey {
        ImageKey {
            aes_key: "0011223344556677".into(),
            xor_key: 0x6F,
            cfg_dword: 1,
            wxid: "wxid_test".into(),
            updated_at: 0,
            account: "test".into(),
        }
    }

    #[test]
    fn legacy_single_xor_roundtrip() {
        let mut plain = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];
        plain.extend_from_slice(&[0x11; 20]);
        let k = 0x88u8;
        let enc: Vec<u8> = plain.iter().map(|&b| b ^ k).collect();
        let (out, ext) = decrypt_dat_bytes(&enc, &sample_key()).unwrap();
        assert_eq!(ext, "jpg");
        assert_eq!(out, plain);
    }

    #[test]
    fn detect_common_headers() {
        assert_eq!(image_ext(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("jpg"));
        assert_eq!(image_ext(b"\x89PNG\r\n\x1a\n1234"), Some("png"));
        assert_eq!(image_ext(b"GIF89a123"), Some("gif"));
        assert_eq!(image_ext(b"RIFF\x10\x00\x00\x00WEBPxxxx"), Some("webp"));
    }

    #[test]
    fn plain_decrypt_does_not_require_key_for_plaintext_image() {
        let jpg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];
        let out = decrypt_dat_plain(&jpg, &sample_key()).unwrap();
        assert_eq!(out, jpg);
    }
}
