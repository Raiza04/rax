//! Core implementation of the encrypted Virtual File System (VFS).
//!
//! This module handles the physical file I/O, cryptographic boundaries,
//! block allocations, and persistent state management of the vault.

use crate::ui;
use directories::ProjectDirs;
use rand::RngExt;
use std::fs::{self, File};
use std::io::{Error, ErrorKind, Read, Result, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::Zeroize;

/// Represents an open, authenticated session with the encrypted vault.
///
/// Holds the underlying file handle, cryptographic keys, and the
/// in-memory representation of the file system table (`InodeTable`).
pub struct Vault {
    /// The physical file handle to the vault on the host OS.
    file: File,
    /// The AES-256-GCM cipher instance used for block encryption/decryption.
    cipher: aes_gcm::Aes256Gcm,
    /// The central directory holding metadata and block allocations.
    pub table: crate::fs::InodeTable,
}

impl Vault {
    /// Creates a new, fully encrypted vault from scratch.
    ///
    /// This process involves generating cryptographic noise to fill the file,
    /// setting up the magic bytes (`RAX1`), generating a master salt, and
    /// writing the initial authentication block and `InodeTable`.
    ///
    /// # Arguments
    /// * `path` - The target location for the new vault file.
    /// * `size_mb` - The total size of the vault in megabytes.
    /// * `admin_pass` - The plaintext password used to derive the encryption key.
    ///
    /// # Errors
    /// Returns an `std::io::Error` if the file cannot be created, if I/O operations fail,
    /// or if cryptographic initialization fails.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::PathBuf;
    ///
    /// let vault_path = PathBuf::from("/home/user/.local/share/rax/vault.rax");
    /// // Creates a 50 MB encrypted vault
    /// let vault = Vault::create(&vault_path, 50, "super_secret_password").unwrap();
    /// ```
    pub fn create(path: &PathBuf, size_mb: usize, admin_pass: &str) -> Result<Vault> {
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;

        // 1. Fill the entire vault with cryptographic noise to hide actual data boundaries
        let mut rng = rand::rng();
        let mut buffer = vec![0u8; 1024 * 1024];

        let pb = ui::create_progress_bar((size_mb as u64) * 1024 * 1024, "Creating vault");

        for _ in 0..size_mb {
            rng.fill(&mut buffer[..]);
            file.write_all(&buffer)?;
            pb.inc(1024 * 1024);
        }
        pb.finish_and_clear();
        // 2. Rewind the file pointer to the beginning to write the header
        file.seek(SeekFrom::Start(0))?;

        // 3. Write header: Magic Bytes identifier and Master Salt
        file.write_all(b"RAX1")?;

        let mut salt = [0u8; 32];
        rand::rng().fill(&mut salt);
        file.write_all(&salt)?;

        // 4. Initialize the crypto engine with the generated salt
        let cipher = crate::crypto::setup_cipher(admin_pass, &salt)?;

        // 5. Write the auth block (The "bouncer" verifying future access)
        crate::crypto::write_encrypted_chunk(&mut file, &cipher, b"RAX_AUTH")?;

        // 6. Create and write the initial InodeTable (The "brain" of the VFS)
        let table = crate::fs::InodeTable::new(size_mb);
        let table_bytes = table.to_bytes()?;
        crate::crypto::write_encrypted_chunk(&mut file, &cipher, &table_bytes)?;

        Ok(Vault {
            file,
            cipher,
            table,
        })
    }

    /// Opens and authenticates an existing vault.
    ///
    /// Verifies the magic bytes, reads the salt, derives the key, and attempts
    /// to decrypt the authentication block. If successful, it loads the `InodeTable` into memory.
    ///
    /// # Arguments
    /// * `path` - The path to the existing vault file.
    /// * `pass_auth` - The plaintext password to attempt authentication.
    ///
    /// # Errors
    /// Returns an error if the file doesn't exist, magic bytes mismatch,
    /// authentication fails (wrong password), or the table cannot be parsed.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::path::PathBuf;
    ///
    /// let vault_path = PathBuf::from("/home/user/.local/share/rax/vault.rax");
    /// // Opens the vault and loads the InodeTable into RAM
    /// let mut vault = Vault::open(&vault_path, "super_secret_password").expect("Access Denied");
    /// ```
    pub fn open(path: &PathBuf, pass_auth: &str) -> Result<Vault> {
        let mut f = fs::OpenOptions::new().read(true).write(true).open(path)?;

        // 1. Verify Magic Bytes to ensure this is a valid rax vault
        let mut magic_bytes = [0u8; 4];
        f.read_exact(&mut magic_bytes)?;

        if &magic_bytes != b"RAX1" {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "vault.rax is corrupted (Invalid Magic Bytes)",
            ));
        }

        // 2. Read the master salt
        let mut salt_header = [0u8; 32];
        f.read_exact(&mut salt_header)?;

        // 3. Initialize the crypto engine using the stored salt
        let cipher = crate::crypto::setup_cipher(pass_auth, &salt_header)?;

        // 4. Read and decrypt the auth block to verify the password
        let auth_decrypted = crate::crypto::read_encrypted_chunk(&mut f, &cipher)?;

        if auth_decrypted != b"RAX_AUTH" {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "Access Denied: Auth Block corrupted or wrong password!",
            ));
        }

        // 5. Read and deserialize the InodeTable into memory
        let table_bytes = crate::crypto::read_encrypted_chunk(&mut f, &cipher)?;
        let table = crate::fs::InodeTable::from_bytes(&table_bytes)?;

        Ok(Vault {
            file: f,
            cipher,
            table,
        })
    }

    /// Dynamically expands the vault container in-place by appending cryptographic noise.
    ///
    /// Enforces crash-consistency by validating the 1 MB system lobby limit before touching
    /// the disk, writing all random filler blocks first, and only committing the resized
    /// `InodeTable` afterward. If an I/O error occurs mid-operation, the container file and
    /// in-memory table are rolled back to their previous state.
    ///
    /// # Arguments
    /// * `additional_mb` - Number of megabytes to append to the vault container.
    ///   Passing `0` is a no-op and immediately returns `Ok(())`.
    ///
    /// # Returns
    /// * `Ok(())` if the container was successfully expanded and metadata synced to disk.
    ///
    /// # Errors
    /// Returns an `std::io::Error` if:
    /// * `additional_mb` causes an arithmetic overflow (`ErrorKind::InvalidInput`).
    /// * The expanded `InodeTable` would exceed the reserved 1 MB system lobby (`ErrorKind::InvalidInput`).
    /// * Seeking, writing random noise, or syncing the updated metadata fails on the host OS.
    pub fn grow(&mut self, additional_mb: usize) -> Result<()> {
        if additional_mb == 0 {
            return Ok(());
        }

        const LOBBY_SIZE: usize = 256 * 4096; // 1 MB reserved header region
        const INODE_TABLE_OFFSET: usize = 80; // Magic + Salt + Auth chunk
        const CHUNK_OVERHEAD: usize = 8 + 12 + 16; // Length prefix + Nonce + AES-GCM tag

        let additional_blocks = additional_mb
            .checked_mul(256)
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "Requested size overflow"))?;

        let current_table_len = self.table.to_bytes()?.len();

        // Verify the grown InodeTable will not overflow into data block 256
        let projected_lobby_usage = INODE_TABLE_OFFSET
            .checked_add(CHUNK_OVERHEAD)
            .and_then(|v| v.checked_add(current_table_len))
            .and_then(|v| v.checked_add(additional_blocks))
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "Lobby size overflow"))?;

        if projected_lobby_usage > LOBBY_SIZE {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Cannot grow vault: expanded InodeTable would exceed the 1 MB system lobby",
            ));
        }

        let old_block_count = self.table.free_blocks.len();
        let original_len = (old_block_count as u64) * 4096;

        // Seek to the exact end of the currently tracked block grid
        self.file.seek(SeekFrom::Start(original_len))?;

        // Append 1 MB chunks of CSPRNG noise; roll back file length on disk failure
        let mut rng = rand::rng();
        let mut buffer = vec![0u8; 1024 * 1024];

        let pb = ui::create_progress_bar((additional_mb as u64) * 1024 * 1024, "Growing vault");

        for _ in 0..additional_mb {
            rng.fill(&mut buffer[..]);
            if let Err(e) = self.file.write_all(&buffer) {
                pb.finish_and_clear();
                let _ = self.file.set_len(original_len);
                let _ = self.file.sync_all();
                return Err(e);
            }
            pb.inc(1024 * 1024);
        }
        pb.finish_and_clear();
        self.file.sync_all()?;

        // Commit metadata change and roll back both RAM and disk if syncing fails
        self.table.grow(additional_mb);
        if let Err(e) = self.sync() {
            self.table.free_blocks.truncate(old_block_count);
            let _ = self.file.set_len(original_len);
            let _ = self.file.sync_all();
            return Err(e);
        }

        Ok(())
    }

    /// Writes exactly 4096 bytes to the physical offset corresponding to the given block index.
    ///
    /// # Arguments
    /// * `block_index` - The logical block index determined by the `InodeTable`.
    /// * `data` - The 4096-byte encrypted payload and metadata to write.
    pub fn write_block(&mut self, block_index: usize, data: &[u8; 4096]) -> Result<()> {
        let offset = block_index * 4096;
        self.file.seek(SeekFrom::Start(offset as u64))?;
        self.file.write_all(data)?;

        Ok(())
    }

    /// Reads exactly 4096 bytes from the physical offset corresponding to the given block index.
    ///
    /// # Arguments
    /// * `block_index` - The logical block index to read from.
    pub fn read_block(&mut self, block_index: usize) -> Result<[u8; 4096]> {
        let offset = block_index * 4096;
        self.file.seek(SeekFrom::Start(offset as u64))?;

        let mut buffer = [0u8; 4096];
        self.file.read_exact(&mut buffer)?;

        Ok(buffer)
    }

    /// Serializes the current `InodeTable`, encrypts it, and writes it back to disk.
    ///
    /// This method ensures that file operations (like allocating blocks or adding files)
    /// are persistently saved to the physical vault file.
    ///
    /// # Errors
    /// Returns an error if serialization, encryption, or disk I/O fails.
    pub fn sync(&mut self) -> Result<()> {
        let data = self.table.to_bytes()?;

        // The InodeTable always starts at offset 80 (after magic bytes, salt, and auth chunk)
        self.file.seek(SeekFrom::Start(80))?;
        crate::crypto::write_encrypted_chunk(&mut self.file, &self.cipher, data.as_ref())?;
        self.file.flush()?;

        Ok(())
    }

    /// Imports a plaintext file from the host OS, encrypts it block-by-block, and stores it in the vault.
    ///
    /// Allocates necessary blocks, pads the last block if needed, encrypts the payload,
    /// and registers a new `Inode` in the table. Optionally removes the original file.
    ///
    /// # Arguments
    /// * `source_path` - Path to the plaintext file on the host OS.
    /// * `remove_sorce` - If true, securely removes the original file after successful import.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// // Assuming `vault` is a previously opened Vault instance
    /// let remove_after_import = true;
    /// vault.put_file("/path/to/my_secret_document.pdf", &remove_after_import).unwrap();
    /// // The file is now encrypted in the vault and the original is deleted
    /// vault.sync().unwrap();
    /// ```
    pub fn put_file(&mut self, source_path: &str, remove_sorce: &bool) -> Result<()> {
        let path = std::path::Path::new(source_path);
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown_file")
            .to_string();

        if self.table.files.iter().any(|f| f.name == filename) {
            return Err(Error::new(
                ErrorKind::AlreadyExists,
                format!("File '{}' already exists in vault", filename),
            ));
        }

        let mut source_file = fs::File::open(source_path)?;

        let metadata = source_file.metadata()?;
        let file_size = metadata.len() as usize;

        // Calculate blocks using round-up division (e.g., 5000 bytes / 4068 = 2 blocks)
        let blocks_needed = file_size.div_ceil(4068);

        let allocated_blocks = self
            .table
            .allocate(blocks_needed)
            .ok_or_else(|| Error::other("Not enough space in vault!!"))?;

        let pb = ui::create_progress_bar(file_size as u64, &format!("Encrypting '{}'", filename));
        let mut buffer = [0u8; 4068];

        for block_index in allocated_blocks.iter() {
            let bytes_read = source_file.read(&mut buffer)?;
            if bytes_read == 0 {
                break;
            } else if bytes_read < 4068 {
                // Pad the remaining buffer with zeros to avoid leaking old memory data
                buffer[bytes_read..].fill(0);
            }

            let payload = crate::crypto::encrypt_block_payload(&self.cipher, &buffer)?;
            self.write_block(*block_index, &payload)?;
            pb.inc(bytes_read as u64);
        }
        pb.finish_and_clear();
        buffer.zeroize();

        let path = std::path::Path::new(source_path);
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown_file")
            .to_string();

        let create_time = metadata
            .created()?
            .duration_since(UNIX_EPOCH)
            .expect("The SystemTime is before 1970!");

        let created_at = create_time.as_secs();

        let new_inode = crate::fs::Inode {
            name: filename,
            size_bytes: file_size as u64,
            created_at,
            blocks: allocated_blocks,
        };

        self.table.files.push(new_inode);

        if *remove_sorce {
            std::fs::remove_file(source_path)?;
        }

        Ok(())
    }

    /// Extracts a file from the vault and saves it decrypted to the host OS.
    ///
    /// # Arguments
    /// * `filename` - The name of the file inside the vault.
    /// * `dest_path` - The destination path on the host OS to save the decrypted file.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// // Assuming `vault` is a previously opened Vault instance
    /// vault.get_file("my_secret_document.pdf", "/tmp/extracted_document.pdf").unwrap();
    /// ```
    pub fn get_file(&mut self, filename: &str, dest_path: &str) -> std::io::Result<()> {
        let inode = self
            .table
            .files
            .iter()
            .find(|f| f.name == filename)
            .cloned()
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "File not found in vault")
            })?;

        let mut out_file = std::fs::File::create(dest_path)?;
        let mut bytes_left = inode.size_bytes as usize;
        let pb = ui::create_progress_bar(inode.size_bytes, &format!("Decrypting '{}'", filename));

        for &block_index in &inode.blocks {
            let encrypted_block = self.read_block(block_index)?;
            let mut payload = crate::crypto::decrypt_block_payload(&self.cipher, &encrypted_block)?;

            // Prevent trailing zero-padding from being written to the extracted file
            let write_len = std::cmp::min(bytes_left, 4068);
            out_file.write_all(&payload[..write_len])?;

            payload.zeroize();
            bytes_left -= write_len;
            pb.inc(write_len as u64);
        }
        pb.finish_and_clear();

        Ok(())
    }

    /// Extracts a file from the vault directly into RAM without touching the host OS disk.
    ///
    /// # Arguments
    /// * `filename` - The name of the file inside the vault.
    ///
    /// # Errors
    /// Returns an error if the file is not found or decryption fails.
    pub fn read_file_to_memory(&mut self, filename: &str) -> Result<Vec<u8>> {
        let inode = self
            .table
            .files
            .iter()
            .find(|f| f.name == filename)
            .cloned()
            .ok_or_else(|| Error::new(ErrorKind::NotFound, "File not found in vault"))?;

        let mut bytes_left = inode.size_bytes as usize;
        // Pre-allocate the exact amount of RAM needed
        let mut memory_buffer = Vec::with_capacity(bytes_left);

        for &block_index in &inode.blocks {
            let encrypted_block = self.read_block(block_index)?;
            let mut payload = crate::crypto::decrypt_block_payload(&self.cipher, &encrypted_block)?;

            let write_len = std::cmp::min(bytes_left, 4068);
            // Append the extracted slice directly to our RAM buffer
            memory_buffer.extend_from_slice(&payload[..write_len]);

            payload.zeroize();
            bytes_left -= write_len;
        }

        Ok(memory_buffer)
    }
}

/// Resolves the absolute path to the main vault file within the user's data directory.
///
/// Follows OS-specific conventions (e.g., `~/.local/share/rax/vault.rax` on Linux).
/// Ensures the parent directories exist before returning the path.
///
/// # Errors
/// Returns an error if the user's home directory cannot be determined or
/// if the directories cannot be created.
///
/// # Examples
///
/// ```no_run
/// let path = get_vault_path().unwrap();
/// println!("Vault will be stored at: {:?}", path);
/// ```
pub fn get_vault_path() -> Result<PathBuf> {
    let proj_dirs = ProjectDirs::from("", "", "rax").ok_or_else(|| {
        Error::new(
            ErrorKind::NotFound,
            "Could not find the user's home directory",
        )
    })?;

    let data_dir = proj_dirs.data_dir();
    fs::create_dir_all(data_dir)?;

    Ok(data_dir.join("vault.rax"))
}

/// Imports an existing `.rax` vault file into the target vault location.
///
/// Validates that the source is a regular file with valid `RAX1` magic bytes before
/// modifying the destination. Protects against accidental data loss by rejecting
/// self-imports and refusing to overwrite an existing vault unless `force` or `backup`
/// is explicitly enabled.
///
/// When `backup` is enabled and a vault already exists at `target`, the existing file
/// is moved to a timestamped backup (`<filename>.bak_<unix_timestamp>`) in the same
/// directory before copying the new vault. If copying fails, the original vault is
/// automatically restored from the backup.
///
/// # Arguments
/// * `source` - Path to the external `.rax` vault file to import.
/// * `target` - Destination path where the vault should be installed (typically from `get_vault_path`).
/// * `force` - If `true`, overwrites an existing vault at `target` without creating a backup.
/// * `backup` - If `true`, renames an existing vault at `target` to a timestamped `.bak` file before importing.
///
/// # Returns
/// * `Ok(())` if the vault was validated and copied to `target` successfully.
///
/// # Errors
/// Returns an `std::io::Error` if:
/// * `source` does not exist or is not a regular file (`ErrorKind::NotFound`).
/// * `source` and `target` resolve to the same physical file (`ErrorKind::InvalidInput`).
/// * Both `force` and `backup` are set simultaneously (`ErrorKind::InvalidInput`).
/// * `target` already exists while both `force` and `backup` are `false` (`ErrorKind::AlreadyExists`).
/// * `source` does not start with valid `RAX1` magic bytes (`ErrorKind::InvalidData`).
/// * Any underlying filesystem read, rename, or copy operation fails.
///
/// # Examples
/// ```no_run
/// use std::path::Path;
///
/// let source = Path::new("/home/user/Downloads/vault.rax");
/// let target = Path::new("/home/user/.local/share/rax/vault.rax");
///
/// // Import while safely preserving any pre-existing vault as a timestamped backup
/// import_vault(source, target, false, true).unwrap();
/// ```
pub fn import_vault(source: &Path, target: &Path, force: bool, backup: bool) -> Result<()> {
    if force && backup {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Cannot use --force and --backup at the same time.",
        ));
    }

    if !source.is_file() {
        return Err(Error::new(
            ErrorKind::NotFound,
            "Source path does not exist or is not a regular file.",
        ));
    }

    if target.exists() {
        if fs::canonicalize(source)? == fs::canonicalize(target)? {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Source and target paths are the same.",
            ));
        }

        if !force && !backup {
            return Err(Error::new(
                ErrorKind::AlreadyExists,
                "Target vault already exists. Use --force to overwrite or --backup to preserve the existing file.",
            ));
        }
    }

    // Validate header before touching any existing vault at the target location
    let mut file = fs::File::open(source)?;
    let mut magic_bytes = [0u8; 4];
    file.read_exact(&mut magic_bytes)?;

    if &magic_bytes != b"RAX1" {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "Source file is not a valid rax vault (invalid magic bytes).",
        ));
    }

    // Move existing target aside if backup was requested
    let mut backup_path = None;
    if backup && target.exists() {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let file_name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("vault.rax");
        let path = target.with_file_name(format!("{}.bak_{}", file_name, timestamp));

        fs::rename(target, &path)?;
        println!("Backup created at: {}", path.display());
        backup_path = Some(path);
    }

    // Copy the validated vault; roll back the backup if copying fails
    if let Err(e) = fs::copy(source, target) {
        if let Some(ref bak) = backup_path {
            let _ = fs::rename(bak, target);
        }
        return Err(e);
    }

    println!(
        "Vault imported from '{}' to '{}'",
        source.display(),
        target.display()
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use tempfile::tempdir;

    /// Tests the lifecycle of creating a vault and subsequently opening it.
    #[test]
    fn test_vault_lifecycle() {
        let dir = tempdir().unwrap();
        let vault_path = dir.path().join("vault.rax");

        let vault = Vault::create(&vault_path, 2, "admin123").unwrap();
        assert!(vault.table.free_blocks[0]);

        let opened_vault = Vault::open(&vault_path, "admin123").unwrap();
        assert_eq!(opened_vault.table.block_size, 4096);
    }

    /// Tests if the vaults opens with the wrong password
    #[test]
    fn test_open_wrong_password() {
        let dir = tempdir().unwrap();
        let vault_path = dir.path().join("vault.rax");

        Vault::create(&vault_path, 2, "admin123").unwrap();

        let result = Vault::open(&vault_path, "wrong_password");
        if let Err(e) = result {
            assert_eq!(e.kind(), ErrorKind::PermissionDenied);
        } else {
            panic!("Vault opened with wrong password, which should not happen.");
        }
    }

    /// Tests if the program handles corrupted files correctly
    #[test]
    fn test_corrupted_magic_bytes() {
        let dir = tempdir().unwrap();
        let vault_path = dir.path().join("vault.rax");

        Vault::create(&vault_path, 2, "admin123").unwrap();

        // Maliciously overwrite the Magic Bytes without triggering the crypto engine
        let mut file = OpenOptions::new().write(true).open(&vault_path).unwrap();
        file.write_all(b"HACK").unwrap();
        file.sync_all().unwrap();

        let result = Vault::open(&vault_path, "admin123");
        if let Err(e) = result {
            assert_eq!(e.kind(), ErrorKind::InvalidData);
        } else {
            panic!("Vault opened with corrupted magic bytes, which should not happen.");
        }
    }

    /// End-to-end integration test: importing a file, checking RAM, and extracting it.
    #[test]
    fn test_file_import_and_extraction() {
        let dir = tempdir().unwrap();
        let vault_path = dir.path().join("vault.rax");

        Vault::create(&vault_path, 2, "admin123").unwrap();
        let mut vault = Vault::open(&vault_path, "admin123").unwrap();

        let source_path = dir.path().join("secret.txt");
        fs::write(&source_path, b"Top Secret File Content").unwrap();

        let remove = false;
        vault
            .put_file(source_path.to_str().unwrap(), &remove)
            .unwrap();

        assert_eq!(vault.table.files.len(), 1);
        assert_eq!(vault.table.files[0].name, "secret.txt");

        let ram_bytes = vault.read_file_to_memory("secret.txt").unwrap();
        assert_eq!(ram_bytes[0..23], b"Top Secret File Content"[..]);

        let dest_path = dir.path().join("extracted.txt");
        vault
            .get_file("secret.txt", dest_path.to_str().unwrap())
            .unwrap();

        let extracted = fs::read(&dest_path).unwrap();
        assert_eq!(extracted[0..23], b"Top Secret File Content"[..]);
    }

    /// Verifies that growing a vault expands the physical file, persists the updated
    /// `InodeTable` across reopens, and leaves existing encrypted files intact.
    #[test]
    fn test_vault_grow_and_reopen() {
        let dir = tempdir().unwrap();
        let vault_path = dir.path().join("vault.rax");

        let mut vault = Vault::create(&vault_path, 2, "admin123").unwrap();

        // Store a file before growing to ensure existing data is untouched
        let source_path = dir.path().join("keep.txt");
        fs::write(&source_path, b"Still intact after grow!").unwrap();
        vault
            .put_file(source_path.to_str().unwrap(), &false)
            .unwrap();
        vault.sync().unwrap();

        // Expand vault from 2 MB to 4 MB
        vault.grow(2).unwrap();

        // Verify exact physical file size on disk (4 MB)
        let disk_size = fs::metadata(&vault_path).unwrap().len();
        assert_eq!(disk_size, 4 * 1024 * 1024);

        // Close and reopen to verify the grown InodeTable was persisted properly
        drop(vault);
        let mut reopened = Vault::open(&vault_path, "admin123").unwrap();
        assert_eq!(reopened.table.free_blocks.len(), 4 * 256);

        let content = reopened.read_file_to_memory("keep.txt").unwrap();
        assert_eq!(content, b"Still intact after grow!");
    }

    /// Ensures that growing by 0 MB is a safe no-op that leaves file size and metadata unchanged.
    #[test]
    fn test_vault_grow_zero_is_noop() {
        let dir = tempdir().unwrap();
        let vault_path = dir.path().join("vault.rax");

        let mut vault = Vault::create(&vault_path, 2, "admin123").unwrap();
        vault.grow(0).unwrap();

        assert_eq!(fs::metadata(&vault_path).unwrap().len(), 2 * 1024 * 1024);
        assert_eq!(vault.table.free_blocks.len(), 2 * 256);
    }

    /// Ensures that exceeding the 1 MB system lobby limit is rejected before touching disk.
    #[test]
    fn test_vault_grow_exceeds_lobby_limit() {
        let dir = tempdir().unwrap();
        let vault_path = dir.path().join("vault.rax");

        let mut vault = Vault::create(&vault_path, 2, "admin123").unwrap();

        // 5000 MB = 1,280,000 blocks > 1 MB lobby capacity (~1,048,576 bytes)
        let err = vault.grow(5000).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);

        // Neither the physical file nor the in-memory table should have changed
        assert_eq!(fs::metadata(&vault_path).unwrap().len(), 2 * 1024 * 1024);
        assert_eq!(vault.table.free_blocks.len(), 2 * 256);
    }

    /// Verifies that a valid `.rax` vault can be imported to an empty target location
    /// and opened with its original password afterward.
    #[test]
    fn test_import_vault_success() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("downloaded.rax");
        let target = dir.path().join("vault.rax");

        Vault::create(&source, 2, "import_pass").unwrap();

        import_vault(&source, &target, false, false).unwrap();

        assert!(target.is_file());
        let opened = Vault::open(&target, "import_pass").unwrap();
        assert_eq!(opened.table.free_blocks.len(), 2 * 256);
    }

    /// Ensures non-vault files (invalid magic bytes) are rejected before modifying the target.
    #[test]
    fn test_import_vault_invalid_magic_bytes() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("fake.rax");
        let target = dir.path().join("vault.rax");

        fs::write(&source, b"NOT_A_RAX_VAULT").unwrap();

        let err = import_vault(&source, &target, false, false).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(!target.exists());
    }

    /// Ensures importing onto an existing target fails safely without `--force` or `--backup`.
    #[test]
    fn test_import_vault_collision_fails_without_flags() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("new.rax");
        let target = dir.path().join("vault.rax");

        Vault::create(&target, 2, "old_pass").unwrap();
        Vault::create(&source, 2, "new_pass").unwrap();

        let err = import_vault(&source, &target, false, false).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);

        // Existing vault must remain completely untouched
        assert!(Vault::open(&target, "old_pass").is_ok());
    }

    /// Verifies that `--backup` preserves the old vault as a timestamped `.bak_` file
    /// while installing the new vault at the target path.
    #[test]
    fn test_import_vault_backup_preserves_existing() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("new.rax");
        let target = dir.path().join("vault.rax");

        Vault::create(&target, 2, "old_pass").unwrap();
        Vault::create(&source, 2, "new_pass").unwrap();

        import_vault(&source, &target, false, true).unwrap();

        // Target now holds the newly imported vault
        assert!(Vault::open(&target, "new_pass").is_ok());
        assert!(Vault::open(&target, "old_pass").is_err());

        // Locate the timestamped backup without depending on an exact second
        let backups: Vec<PathBuf> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("vault.rax.bak_"))
            })
            .collect();

        assert_eq!(backups.len(), 1);
        assert!(Vault::open(&backups[0], "old_pass").is_ok());
    }

    /// Verifies that `--force` overwrites an existing vault without creating a backup file.
    #[test]
    fn test_import_vault_force_overwrites_existing() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("new.rax");
        let target = dir.path().join("vault.rax");

        Vault::create(&target, 2, "old_pass").unwrap();
        Vault::create(&source, 2, "new_pass").unwrap();

        import_vault(&source, &target, true, false).unwrap();

        assert!(Vault::open(&target, "new_pass").is_ok());
        assert!(Vault::open(&target, "old_pass").is_err());

        let has_backup = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("vault.rax.bak_"))
            });
        assert!(!has_backup);
    }

    /// Covers defensive edge cases: self-import, conflicting flags, and missing source paths.
    #[test]
    fn test_import_vault_edge_cases() {
        let dir = tempdir().unwrap();
        let vault_path = dir.path().join("vault.rax");
        let missing_path = dir.path().join("does_not_exist.rax");

        Vault::create(&vault_path, 2, "same_pass").unwrap();

        // 1. Self-import must be rejected without corrupting the vault
        let self_err = import_vault(&vault_path, &vault_path, true, false).unwrap_err();
        assert_eq!(self_err.kind(), ErrorKind::InvalidInput);
        assert!(Vault::open(&vault_path, "same_pass").is_ok());

        // 2. Simultaneous --force and --backup must be rejected
        let conflict_err = import_vault(&vault_path, &missing_path, true, true).unwrap_err();
        assert_eq!(conflict_err.kind(), ErrorKind::InvalidInput);

        // 3. Non-existent source path must return NotFound
        let missing_err = import_vault(&missing_path, &vault_path, true, false).unwrap_err();
        assert_eq!(missing_err.kind(), ErrorKind::NotFound);
    }
}
