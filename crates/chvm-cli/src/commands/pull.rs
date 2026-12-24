use crate::cli::PullArgs;
use chvm_lib::oci::registry::normalize_reference;
use chvm_lib::oci::{registry_from_image_ref, resolve_credentials};
use chvm_lib::vm::VmManager;

pub async fn execute(manager: &mut VmManager, args: &PullArgs) -> anyhow::Result<()> {
    let registry = registry_from_image_ref(&args.image);
    let credentials = resolve_credentials(&registry);
    println!("Pulling {}", normalize_reference(&args.image));
    let known: Vec<String> = (manager.image_cache.list().iter())
        .map(|image| image.digest.clone())
        .collect();
    let cached = manager.pull(&args.image, &credentials).await?;
    println!("Digest: {}", cached.digest);
    println!("Status: {}", status(&args.image, &cached.digest, &known));
    Ok(())
}

fn status(image: &str, digest: &str, known: &[String]) -> String {
    if known.iter().any(|known| known == digest) {
        format!("Image is up to date for {image}")
    } else {
        format!("Downloaded newer image for {image}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cached_image_is_not_reported_as_downloaded() {
        let known = ["sha256:a".to_string()];
        assert_eq!(
            status("alpine", "sha256:a", &known),
            "Image is up to date for alpine"
        );
        assert_eq!(
            status("alpine", "sha256:b", &known),
            "Downloaded newer image for alpine"
        );
    }
}
