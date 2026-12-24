use base64::{engine::general_purpose::STANDARD, Engine};
use minisign_verify::{PublicKey, Signature};
use std::{env, error::Error, fs};

fn decode(value: &str) -> Result<String, Box<dyn Error>> {
    Ok(String::from_utf8(STANDARD.decode(value.trim())?)?)
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let public = PublicKey::decode(&decode(&args.next().ok_or("missing updater public key")?)?)?;
    for path in args {
        let signature = fs::read_to_string(format!("{path}.sig"))?;
        let signature = Signature::decode(&decode(&signature)?)?;
        public.verify(&fs::read(&path)?, &signature, false)?;
        println!("Verified {path}");
    }
    Ok(())
}
