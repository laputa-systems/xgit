##! Packages one staged xgit prefix with Buildlib's release_assets: a deterministic
##! `.tar.xz`, a per-target manifest and a sorted `SHA256SUMS`.
##!
##! Usage: xsh scripts/package_assets.xsh -- SOURCE PRODUCT VERSION TARGET OUT_DIR REVISION LOCK_SHA256
##!
##! `XGIT_PACKAGE_EXTRA_JSON` names extra manifest fields as a JSON object and
##! `SOURCE_DATE_EPOCH` sets the archive timestamp.

use release_assets

error PackageError = Invalid(message: Str)

proc invalid(message: Str) -> Error {
  PackageError.Invalid(message:)
}

proc extra_fields() -> Result[Map[Any], Error] {
  let text = env.get_or("XGIT_PACKAGE_EXTRA_JSON", "")?
  if text == "" {
    return Ok({})
  }
  Ok(json.decode(text)?.require(Map[Any])?)
}

proc archive_mtime() -> Result[Int, Error] {
  let text = env.get_or("SOURCE_DATE_EPOCH", "")?
  if text == "" {
    return Ok(0)
  }
  Ok(text.trim().parse_int()?)
}

proc package(arguments: List[Str]) -> Result[Unit, Error] {
  if arguments.len() != 7 {
    return Err(invalid("expected SOURCE PRODUCT VERSION TARGET OUT_DIR REVISION LOCK_SHA256"))
  }
  let source = Path(arguments[0])
  let product = arguments[1]
  let version = arguments[2]
  let target = arguments[3]
  let out = Path(arguments[4])
  let revision = arguments[5]
  let lock = arguments[6]
  let archive_name = release_assets.archive_name(product, version, target)?
  let manifest = release_assets.build_manifest(product, version, target, revision, lock, extra_fields()?)?
  let archive = release_assets.create_archive(source, fp"{out}/{archive_name}", archive_mtime()?)?
  let written = release_assets.write_manifest(out, manifest)?
  let sums = release_assets.write_sha256sums(out)?
  release_assets.verify_sha256sums(out)?
  print f"{archive} {written} {sums}"
  Ok()
}

match package(args) {
  Ok(_) => {}
  Err(PackageError.Invalid {message}) => {
    eprint f"package_assets: {message}"
    exit 2
  }
  Err(failure) => {
    eprint f"package_assets: {failure.message}"
    exit 1
  }
}
