//! A real SSH/SFTP round trip: start the server with a fixed password, log
//! in with a client, and put a file on the served root and read it back.

use russh::client;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::OpenFlags;
use skyward_ftp::{Outcome, Authenticator};
use std::fs;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Client;

impl client::Handler for Client {
    type Error = anyhow::Error;

    async fn check_server_key(&mut self, _key: &russh::keys::PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

struct FixedRoot(Result<std::path::PathBuf, ()>);

impl Authenticator for FixedRoot {
    fn authenticate(&self, _user: &str, password: &str) -> Outcome {
        if password == "482913" {
            match &self.0 {
                Ok(root) => Outcome::Allow { root: root.clone() },
                Err(()) => Outcome::Deny,
            }
        } else {
            Outcome::Deny
        }
    }
}

#[tokio::test]
async fn a_client_can_put_and_get_a_file_over_sftp() {
    // A unique root under the temp dir.
    let root = std::env::temp_dir().join(format!("skyward-sftp-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let server = skyward_ftp::sftp::Server::start_with_key_path("127.0.0.1:0".parse().unwrap(), FixedRoot(Ok(root.clone())), root.join("hostkey")).unwrap();
    let addr = server.local_addr();

    let config = Arc::new(client::Config::default());
    let mut session = client::connect(config, addr, Client).await.unwrap();
    assert!(session.authenticate_password("root", "482913").await.unwrap().success());

    let channel = session.channel_open_session().await.unwrap();
    channel.request_subsystem(true, "sftp").await.unwrap();
    let sftp = SftpSession::new(channel.into_stream()).await.unwrap();

    let flags = OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE | OpenFlags::READ;
    let mut file = sftp.open_with_flags("hello.txt", flags).await.unwrap();
    file.write_all(b"hello from sftp").await.unwrap();
    file.flush().await.unwrap();
    drop(file);

    let mut file = sftp.open_with_flags("hello.txt", OpenFlags::READ).await.unwrap();
    let mut got = Vec::new();
    file.read_to_end(&mut got).await.unwrap();
    assert_eq!(got, b"hello from sftp");

    assert!(root.join("hello.txt").exists(), "the file landed in the granted root");
    let _ = fs::remove_dir_all(&root);
    server.stop();
}

#[tokio::test]
async fn a_wrong_password_is_refused() {
    let root = std::env::temp_dir().join(format!("skyward-sftp-deny-{}", std::process::id()));
    let _ = fs::create_dir_all(&root);
    let server = skyward_ftp::sftp::Server::start_with_key_path("127.0.0.1:0".parse().unwrap(), FixedRoot(Ok(root.clone())), root.join("hostkey")).unwrap();
    let addr = server.local_addr();

    let config = Arc::new(client::Config::default());
    let mut session = client::connect(config, addr, Client).await.unwrap();
    assert!(!session.authenticate_password("root", "wrong").await.unwrap().success());
    server.stop();
    let _ = fs::remove_dir_all(&root);
}
