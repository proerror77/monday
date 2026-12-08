#![forbid(unsafe_code)]
use anyhow::{bail, ensure, Context, Result};
use hft_research_platform::release_publisher::{
    self, PublicationRequest, PublisherPolicy, ReleaseGateway,
};
use std::{io::Read, path::Path};

fn read_secret(path: &str) -> Result<String> {
    let metadata = std::fs::metadata(path)?;
    ensure!(
        metadata.is_file() && metadata.len() <= 64 * 1024,
        "unbounded secret file"
    );
    let mut secret = String::new();
    std::fs::File::open(path)?
        .take(64 * 1024 + 1)
        .read_to_string(&mut secret)?;
    ensure!(
        secret.len() <= 64 * 1024 && !secret.trim().is_empty(),
        "invalid secret file"
    );
    Ok(secret.trim().into())
}
#[tokio::main]
#[expect(
    clippy::disallowed_methods,
    reason = "control-plane wall-clock boundary"
)]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    match args.iter().skip(1).map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["--version"]=>println!("research-release-publisher {}", option_env!("MONDAY_SOURCE_REVISION").unwrap_or("unknown")),
        ["budget-plan",root,context,products,policy]=>{
            let policy=release_publisher::read_json(Path::new(policy))?;
            let binding=release_publisher::read_json(Path::new(context))?;
            println!("{}",serde_json::to_string(&release_publisher::budget_plan(Path::new(root),&binding,products,&policy)?)?);
        }
        ["budget-init",policy,context,plan,envelope,ledger]=>{
            let policy=release_publisher::read_json(Path::new(policy))?;
            let binding=release_publisher::read_json(Path::new(context))?;
            let plan=release_publisher::read_json(Path::new(plan))?;
            let envelope=release_publisher::read_json(Path::new(envelope))?;
            let ledger=release_publisher::initialize_budget(&std::env::current_dir()?,&policy,binding,plan,envelope,Path::new(ledger))?;
            println!("{}",serde_json::to_string(&ledger.status()?)?);
        }
        ["budget-summary",ledger]=>{
            let ledger=hft_research_platform::release_budget::Ledger::from_path(Path::new(ledger))?;
            println!("{}",serde_json::to_string(&ledger.status()?)?);
        }
        ["sign-import-admission",policy,admission,key_id,key]=>{
            let policy:PublisherPolicy=release_publisher::read_json(Path::new(policy))?;
            let admission:release_publisher::ImportAdmission=release_publisher::read_json(Path::new(admission))?;
            let key=release_publisher::read_signing_key(Path::new(key))?;
            let signed=release_publisher::SignedImportAdmission::sign(admission,(*key_id).to_owned(),&key,&policy,chrono::Utc::now().timestamp_millis())?;
            println!("{}",serde_json::to_string(&signed)?);
        }
        ["oss-check-config",policy,key,manifest,repository,product,image_repository,source,session]=>{
            let policy:PublisherPolicy=release_publisher::read_json(Path::new(policy))?;
            let key=release_publisher::read_signing_key(Path::new(key))?;
            release_publisher::check_publication_configuration(&policy,&key,Path::new(manifest),repository,product,image_repository)?;
            release_publisher::check_source_authority(&std::env::current_dir()?,repository,source)?;
            ReleaseGateway::oss(policy.oss.as_ref().context("OSS policy required")?,Path::new(session))?.check_oss(source).await?;
            println!("release issuer and OSS configuration verified");
        }
        ["oss-publish",root,request,policy,key,session]=>{
            let request:PublicationRequest=release_publisher::read_json(Path::new(request))?;
            let policy:PublisherPolicy=release_publisher::read_json(Path::new(policy))?;
            let key=release_publisher::read_signing_key(Path::new(key))?;
            let store=ReleaseGateway::oss(policy.oss.as_ref().context("OSS policy required")?,Path::new(session))?;
            println!("{}",serde_json::to_string(&release_publisher::publish(Path::new(root),&request,&policy,&key,&store).await?)?);
        }
        ["check-config",policy,key,manifest,repository,product,image_repository,endpoint,token]=>{
            let policy:PublisherPolicy=release_publisher::read_json(Path::new(policy))?;
            let key=release_publisher::read_signing_key(Path::new(key))?;
            release_publisher::check_publication_configuration(&policy,&key,Path::new(manifest),repository,product,image_repository)?;
            ReleaseGateway::with_tls(endpoint,read_secret(token)?,&policy.tls)?.check_transport().await?;
            println!("release issuer configuration verified");
        }
        ["scope-plan",root,source,software_run,software_products,product,policy]=>{
            let policy:PublisherPolicy=release_publisher::read_json(Path::new(policy))?;
            println!("{}",serde_json::to_string(&release_publisher::scope_plan(Path::new(root),source,software_run.parse()?,software_products,product,&policy)?)?);
        }
        ["plan",root,request,policy]=>{
            let request:PublicationRequest=release_publisher::read_json(Path::new(request))?;
            let policy:PublisherPolicy=release_publisher::read_json(Path::new(policy))?;
            println!("{}",serde_json::to_string(&release_publisher::plan(Path::new(root),&request,&policy)?)?);
        }
        ["publish",root,request,policy,key,endpoint,token]=>{
            let request:PublicationRequest=release_publisher::read_json(Path::new(request))?;
            let policy:PublisherPolicy=release_publisher::read_json(Path::new(policy))?;
            let key=release_publisher::read_signing_key(Path::new(key))?;
            let token=read_secret(token)?;
            let gateway=ReleaseGateway::with_tls(endpoint,token,&policy.tls)?;
            println!("{}",serde_json::to_string(&release_publisher::publish(Path::new(root),&request,&policy,&key,&gateway).await?)?);
        }
        _=>bail!("usage: research-release-publisher --version | budget-plan ROOT CONTEXT SOFTWARE_PRODUCTS POLICY | budget-init POLICY CONTEXT BUDGET_PLAN ENVELOPE LEDGER | budget-summary LEDGER | sign-import-admission POLICY ADMISSION KEY_ID EXISTING_PRIVATE_KEY_FILE | oss-check-config POLICY KEY SOFTWARE_MANIFEST REPOSITORY PRODUCT IMAGE_REPOSITORY SOURCE SESSION | oss-publish ROOT REQUEST POLICY KEY SESSION | check-config POLICY PRIVATE_KEY_FILE SOFTWARE_MANIFEST REPOSITORY PRODUCT IMAGE_REPOSITORY HTTPS_GATEWAY TOKEN_FILE | scope-plan ROOT SOURCE SOFTWARE_RUN SOFTWARE_PRODUCTS PRODUCT POLICY | plan SOURCE_ROOT REQUEST POLICY | publish SOURCE_ROOT REQUEST POLICY PRIVATE_KEY_FILE HTTPS_GATEWAY TOKEN_FILE"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_secret_accepts_bounded_non_empty_file_and_rejects_empty_or_oversized() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ok = dir.path().join("ok.secret");
        std::fs::write(&ok, "  token-value \n")?;
        assert_eq!(read_secret(ok.to_str().unwrap())?, "token-value");

        let empty = dir.path().join("empty.secret");
        std::fs::write(&empty, "   \n")?;
        assert!(read_secret(empty.to_str().unwrap()).is_err());

        let oversized = dir.path().join("oversized.secret");
        std::fs::write(&oversized, vec![b'a'; 64 * 1024 + 1])?;
        assert!(read_secret(oversized.to_str().unwrap()).is_err());
        Ok(())
    }
}
