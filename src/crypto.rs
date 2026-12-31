//! 微信 4.x 本地数据库加解密（SQLCipher 4 兼容：AES-256-CBC + HMAC-SHA512 校验，页大小 4096）

use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, KeyInit};
use aes::Aes256;
use anyhow::{bail, Context, Result};
use hmac::{Hmac, Mac};
use sha2::Sha512;

use crate::hexutil::hex_decode;

pub const PAGE_SZ: usize = 4096;
pub const KEY_SZ: usize = 32;
pub const SALT_SZ: usize = 16;
pub const RESERVE_SZ: usize = 80; // IV(16) + HMAC-SHA512(64)
const SQLITE_HDR: &[u8; 16] = b"SQLite format 3\0";
const WAL_HEADER_SZ: usize = 32;
const WAL_FRAME_HEADER_SZ: usize = 24;

type HmacSha512 = Hmac<Sha512>;

/// PBKDF2-HMAC-SHA512，迭代 2 次，输出 32 字节（SQLCipher 4 的 HMAC key 派生方式）
fn pbkdf2_sha512_iter2(password: &[u8], salt: &[u8]) -> [u8; KEY_SZ] {
    let prf = |data: &[u8]| -> [u8; 64] {
        let mut m = <HmacSha512 as Mac>::new_from_slice(password).expect("HMAC 接受任意长度密钥");
        m.update(data);
        let out = m.finalize().into_bytes();
        let mut r = [0u8; 64];
        r.copy_from_slice(&out);
        r
    };
    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1u32.to_be_bytes());
    let u1 = prf(&salt_block);
    let u2 = prf(&u1);
    let mut key = [0u8; KEY_SZ];
    for i in 0..KEY_SZ {
        key[i] = u1[i] ^ u2[i];
    }
    key
}

/// 用 page 1 的 HMAC 校验 enc_key 是否正确
pub fn verify_enc_key(enc_key: &[u8], page1: &[u8]) -> bool {
    if page1.len() < PAGE_SZ || enc_key.len() != KEY_SZ {
        return false;
    }
    let salt = &page1[..SALT_SZ];
    let mut mac_salt = [0u8; SALT_SZ];
    for i in 0..SALT_SZ {
        mac_salt[i] = salt[i] ^ 0x3a;
    }
    let mac_key = pbkdf2_sha512_iter2(enc_key, &mac_salt);
    let mut mac = <HmacSha512 as Mac>::new_from_slice(&mac_key).expect("HMAC key 长度固定");
    // 数据库页 1 的 HMAC 覆盖: salt 之后到 4096-80+16 的内容 + 页号(LE u32)
    mac.update(&page1[SALT_SZ..PAGE_SZ - RESERVE_SZ + 16]);
    mac.update(&1u32.to_le_bytes());
    let computed = mac.finalize().into_bytes();
    let stored = &page1[PAGE_SZ - 64..PAGE_SZ];
    computed.as_slice() == stored
}

/// AES-256-CBC 解密（无 padding，长度必须为 16 的倍数）
fn aes256_cbc_decrypt(enc_key: &[u8; KEY_SZ], iv: &[u8; 16], ciphertext: &[u8], out: &mut [u8]) {
    let cipher = Aes256::new(GenericArray::from_slice(enc_key));
    let mut prev = *iv;
    for (cin, cout) in ciphertext.chunks_exact(16).zip(out.chunks_exact_mut(16)) {
        let mut block = GenericArray::<u8, aes::cipher::consts::U16>::clone_from_slice(cin);
        cipher.decrypt_block(&mut block);
        for i in 0..16 {
            cout[i] = block[i] ^ prev[i];
        }
        prev.copy_from_slice(cin);
    }
}

/// 解密单个 4096 字节页
pub fn decrypt_page(enc_key: &[u8; KEY_SZ], page: &[u8], pgno: u32, out: &mut [u8; PAGE_SZ]) {
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&page[PAGE_SZ - RESERVE_SZ..PAGE_SZ - RESERVE_SZ + 16]);
    if pgno == 1 {
        // 首页前 16 字节是 salt，明文头为 "SQLite format 3\0"
        let ciphertext = &page[SALT_SZ..PAGE_SZ - RESERVE_SZ];
        let mut plain = [0u8; PAGE_SZ - RESERVE_SZ - SALT_SZ];
        aes256_cbc_decrypt(enc_key, &iv, ciphertext, &mut plain);
        out[..16].copy_from_slice(SQLITE_HDR);
        out[16..16 + plain.len()].copy_from_slice(&plain);
        for b in &mut out[PAGE_SZ - RESERVE_SZ..] {
            *b = 0;
        }
    } else {
        let ciphertext = &page[..PAGE_SZ - RESERVE_SZ];
        let mut plain = [0u8; PAGE_SZ - RESERVE_SZ];
        aes256_cbc_decrypt(enc_key, &iv, ciphertext, &mut plain);
        out[..plain.len()].copy_from_slice(&plain);
        for b in &mut out[PAGE_SZ - RESERVE_SZ..] {
            *b = 0;
        }
    }
}

/// 整库解密到 out_path
pub fn full_decrypt(db_path: &Path, out_path: &Path, enc_key_hex: &str) -> Result<usize> {
    let key_vec = hex_decode(enc_key_hex).context("enc_key 不是合法十六进制")?;
    if key_vec.len() != KEY_SZ {
        bail!("enc_key 长度应为 32 字节");
    }
    let mut enc_key = [0u8; KEY_SZ];
    enc_key.copy_from_slice(&key_vec);

    let mut fin =
        File::open(db_path).with_context(|| format!("打开数据库失败: {}", db_path.display()))?;
    let file_size = fin.metadata()?.len() as usize;
    if file_size < PAGE_SZ {
        bail!("数据库文件不完整（小于 1 页）: {}", db_path.display());
    }
    // 解密前先校验 page1 的 HMAC，避免错误密钥生成垃圾缓存并污染缓存元信息
    let mut page1 = [0u8; PAGE_SZ];
    if read_full(&mut fin, &mut page1)? < PAGE_SZ {
        bail!("读取数据库首页失败: {}", db_path.display());
    }
    if !verify_enc_key(&enc_key, &page1) {
        bail!(
            "密钥校验失败（数据库 salt/HMAC 不匹配）: {}",
            db_path.display()
        );
    }
    fin.seek(SeekFrom::Start(0))?;
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut reader = BufReader::with_capacity(1 << 20, fin);
    let mut writer = BufWriter::with_capacity(1 << 20, File::create(out_path)?);

    let mut page = [0u8; PAGE_SZ];
    let mut out = [0u8; PAGE_SZ];
    let mut pgno: u32 = 1;
    loop {
        let n = read_full(&mut reader, &mut page)?;
        if n == 0 {
            break;
        }
        if n < PAGE_SZ {
            for b in &mut page[n..] {
                *b = 0;
            }
        }
        decrypt_page(&enc_key, &page, pgno, &mut out);
        writer.write_all(&out)?;
        pgno += 1;
    }
    writer.flush()?;
    Ok((file_size / PAGE_SZ).max(pgno as usize - 1))
}

fn read_full<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(filled)
}

/// 把 -wal 中已提交的帧解密后补写进已解密的缓存库
pub fn decrypt_wal(wal_path: &Path, out_path: &Path, enc_key_hex: &str) -> Result<usize> {
    if !wal_path.exists() {
        return Ok(0);
    }
    let key_vec = hex_decode(enc_key_hex).context("enc_key 不是合法十六进制")?;
    if key_vec.len() != KEY_SZ {
        bail!("enc_key 长度应为 32 字节");
    }
    let mut enc_key = [0u8; KEY_SZ];
    enc_key.copy_from_slice(&key_vec);

    let wal_size = fs::metadata(wal_path)?.len() as usize;
    if wal_size <= WAL_HEADER_SZ {
        return Ok(0);
    }
    let mut wf = BufReader::with_capacity(1 << 20, File::open(wal_path)?);
    let mut wal_hdr = [0u8; WAL_HEADER_SZ];
    if read_full(&mut wf, &mut wal_hdr)? < WAL_HEADER_SZ {
        return Ok(0);
    }
    let wal_salt1 = u32::from_be_bytes([wal_hdr[16], wal_hdr[17], wal_hdr[18], wal_hdr[19]]);
    let wal_salt2 = u32::from_be_bytes([wal_hdr[20], wal_hdr[21], wal_hdr[22], wal_hdr[23]]);
    let frame_size = WAL_FRAME_HEADER_SZ + PAGE_SZ;

    // 第一遍：找到最后一个提交帧（db_size != 0）的位置；提交帧之后的尾帧属于未提交事务，不能写入
    let mut commit_end = 0usize;
    {
        let mut scan = BufReader::with_capacity(1 << 20, File::open(wal_path)?);
        let mut tmp = [0u8; WAL_HEADER_SZ];
        if read_full(&mut scan, &mut tmp)? < WAL_HEADER_SZ {
            return Ok(0);
        }
        let mut fh = [0u8; WAL_FRAME_HEADER_SZ];
        let mut ep = [0u8; PAGE_SZ];
        let mut pos = WAL_HEADER_SZ;
        loop {
            if read_full(&mut scan, &mut fh)? < WAL_FRAME_HEADER_SZ {
                break;
            }
            if read_full(&mut scan, &mut ep)? < PAGE_SZ {
                break;
            }
            pos += frame_size;
            let fs1 = u32::from_be_bytes([fh[8], fh[9], fh[10], fh[11]]);
            let fs2 = u32::from_be_bytes([fh[12], fh[13], fh[14], fh[15]]);
            let db_size = u32::from_be_bytes([fh[4], fh[5], fh[6], fh[7]]);
            if fs1 == wal_salt1 && fs2 == wal_salt2 && db_size != 0 {
                commit_end = pos;
            }
        }
    }
    if commit_end == 0 {
        return Ok(0);
    }

    // 第二遍：只把已提交帧解密写回缓存库
    let mut wf = BufReader::with_capacity(1 << 20, File::open(wal_path)?);
    let mut del_hdr = [0u8; WAL_HEADER_SZ];
    read_full(&mut wf, &mut del_hdr)?;
    let mut df = OpenOptions::new().read(true).write(true).open(out_path)?;
    let mut patched = 0usize;
    let mut fh = [0u8; WAL_FRAME_HEADER_SZ];
    let mut ep = [0u8; PAGE_SZ];
    let mut dec = [0u8; PAGE_SZ];
    let mut pos = WAL_HEADER_SZ;
    while pos < commit_end {
        if read_full(&mut wf, &mut fh)? < WAL_FRAME_HEADER_SZ {
            break;
        }
        if read_full(&mut wf, &mut ep)? < PAGE_SZ {
            break;
        }
        pos += frame_size;
        let pgno = u32::from_be_bytes([fh[0], fh[1], fh[2], fh[3]]);
        let fs1 = u32::from_be_bytes([fh[8], fh[9], fh[10], fh[11]]);
        let fs2 = u32::from_be_bytes([fh[12], fh[13], fh[14], fh[15]]);
        if pgno == 0 || pgno > 1_000_000 {
            continue;
        }
        if fs1 != wal_salt1 || fs2 != wal_salt2 {
            continue;
        }
        decrypt_page(&enc_key, &ep, pgno, &mut dec);
        df.seek(SeekFrom::Start((pgno as u64 - 1) * PAGE_SZ as u64))?;
        df.write_all(&dec)?;
        patched += 1;
    }
    df.flush()?;
    Ok(patched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_key_length_check() {
        assert!(!verify_enc_key(&[0u8; 16], &[0u8; PAGE_SZ]));
    }

    #[test]
    fn cbc_roundtrip_layout() {
        // 仅验证解密不会越界 / 不 panic（用全零密文 + 全零 key）
        let key = [0u8; 32];
        let page = [0u8; PAGE_SZ];
        let mut out = [0u8; PAGE_SZ];
        decrypt_page(&key, &page, 1, &mut out);
        assert_eq!(&out[..16], SQLITE_HDR);
        decrypt_page(&key, &page, 2, &mut out);
        assert_eq!(out.len(), PAGE_SZ);
    }
}
