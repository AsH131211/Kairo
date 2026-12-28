use std::{collections::HashMap, env, error::Error, path::PathBuf};

use tauri_bundler::{
	AppImageSettings, BundleBinary, BundleSettings, DebianSettings, PackageSettings, PackageType,
	RpmSettings, SettingsBuilder, bundle_project,
};

fn main() -> Result<(), Box<dyn Error>> {
	env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
	let mut args = env::args().skip(1);
	let version = args.next().ok_or("expected Kairo version")?;
	let output = PathBuf::from(args.next().ok_or("expected output directory")?);
	let formats = args
		.map(|format| match format.as_str() {
			"deb" => Ok(PackageType::Deb),
			"rpm" => Ok(PackageType::Rpm),
			"appimage" => Ok(PackageType::AppImage),
			_ => Err(format!("unknown package format: {format}")),
		})
		.collect::<Result<Vec<_>, _>>()?;
	if formats.is_empty() {
		return Err("expected at least one package format".into());
	}

	let packaging = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
	let root = packaging.join("../..");
	let desktop = packaging.join("Kairo.desktop");
	let licenses = [
		("copyright", root.join("LICENSE")),
		(
			"HatchZip-MIT",
			root.join("crates/hatchzip-core/LICENSE-MIT"),
		),
		(
			"HatchZip-Apache-2.0",
			root.join("crates/hatchzip-core/LICENSE-APACHE"),
		),
	];
	let license_files = |directory: &str| {
		licenses
			.iter()
			.map(|(name, source)| (PathBuf::from(directory).join(name), source.clone()))
			.collect::<HashMap<_, _>>()
	};
	let description = "Native GTK4 file manager";
	let settings = SettingsBuilder::new()
		.project_out_directory(&output)
		.local_tools_directory(output.parent().ok_or("expected an absolute output path")?)
		.binary_patching(false)
		.binaries(vec![BundleBinary::new("kairo".into(), true)])
		.package_types(formats)
		.package_settings(PackageSettings {
			product_name: "Kairo".into(),
			version,
			description: description.into(),
			homepage: Some("https://github.com/AsH131211/Kairo".into()),
			authors: Some(vec!["AsH131211 <aswanth.ash1312@gmail.com>".into()]),
			default_run: Some("kairo".into()),
		})
		.bundle_settings(BundleSettings {
			identifier: Some("io.github.kairo.FileManager".into()),
			icon: Some(vec![
				output
					.join("kairo.png")
					.to_str()
					.ok_or("invalid icon path")?
					.into(),
			]),
			license: Some("MIT".into()),
			short_description: Some(description.into()),
			long_description: Some(
				concat!(
					"A Linux file manager with grid and details views, ",
					"removable drive support, and archive tools."
				)
				.into(),
			),
			deb: DebianSettings {
				depends: Some(strings(&[
					"libc6 (>= 2.39)",
					"libadwaita-1-0 (>= 1.5)",
					"libgtk-4-1 (>= 4.8)",
					"libglib2.0-0t64",
					"libgcc-s1",
					"libarchive-tools",
					"adwaita-icon-theme",
					"hicolor-icon-theme",
				])),
				recommends: Some(strings(&["gvfs", "gvfs-backends", "sudo"])),
				files: license_files("/usr/share/doc/kairo"),
				desktop_template: Some(desktop.clone()),
				section: Some("utils".into()),
				..Default::default()
			},
			rpm: RpmSettings {
				depends: Some(strings(&[
					"libc.so.6(GLIBC_2.39)(64bit)",
					"libadwaita",
					"gtk4",
					"glib2",
					"libgcc",
					"bsdtar",
					"adwaita-icon-theme",
					"hicolor-icon-theme",
				])),
				recommends: Some(strings(&["gvfs", "gvfs-mtp", "sudo"])),
				files: license_files("/usr/share/licenses/kairo"),
				desktop_template: Some(desktop),
				..Default::default()
			},
			appimage: AppImageSettings {
				files: license_files("/usr/share/licenses/kairo"),
				..Default::default()
			},
			..Default::default()
		})
		.log_level(log::Level::Warn)
		.build()?;
	for bundle in bundle_project(&settings)? {
		for path in bundle.bundle_paths {
			println!("{}", path.display());
		}
	}
	Ok(())
}

fn strings(values: &[&str]) -> Vec<String> {
	values.iter().map(|value| (*value).into()).collect()
}
