##! Diagnostic adaptation of packages/git/proof.xsh for an xgit rootfs on a macOS
##! or Linux host: keeps package metadata, --exec-path, init, commit, clone and HEAD
##! equality, and prints the truthful --version instead of pinning 2.56.0.
use pm.proof

proc git_output(git: Path, work: Path, arguments: List[Str]) [fs, process, env, error] -> Result[Str] {
  let environment = {
    HOME: f"{work}", GIT_CONFIG_NOSYSTEM: "1",
    GIT_AUTHOR_NAME: "proof", GIT_AUTHOR_EMAIL: "proof@laputa.invalid",
    GIT_COMMITTER_NAME: "proof", GIT_COMMITTER_EMAIL: "proof@laputa.invalid",
  }
  let argv = [f"{git}", @arguments]
  let out = cd (work) { env (environment) { run.text @argv }? }?
  out.trim()
}

proc main(rootfs = p"/rootfs") [fs, process, env, error] {
  proof.package_metadata(rootfs, "git")
  let git = fp"{rootfs}/usr/bin/git"
  let exec_path = fp"{rootfs}/usr/libexec/git-core"
  let version = run.text $git "--version"
  print f"git-version: {version.trim()}"
  proof.ensure("(xgit " in version, "git-version", f"git --version does not name xgit: {version.trim()}")
  let reported = run.text $git "--exec-path"
  proof.ensure(reported.trim() == f"{exec_path}", "git-exec-path", f"git finds its helpers at {reported.trim()}, not {exec_path}")
  tempdir tmp at fp"{rootfs}/var/tmp/proof-git" {
    let source = fp"{tmp}/source"
    let clone = fp"{tmp}/clone"
    source.mkdir()
    clone.mkdir()
    let _ = git_output(git, source, ["init", "--quiet", "--initial-branch=main"])?
    fp"{source}/hello.txt".write("hello\n")
    let _ = git_output(git, source, ["add", "hello.txt"])?
    let _ = git_output(git, source, ["commit", "--quiet", "--message", "proof"])?
    let _ = git_output(git, tmp, ["clone", "--quiet", f"{source}", f"{clone}/work"])?
    let cloned = fp"{clone}/work/hello.txt".read_text()?
    proof.ensure(cloned == "hello\n", "git-clone", f"cloned file differs: {cloned}")
    let head = git_output(git, fp"{clone}/work", ["rev-parse", "HEAD"])?
    let origin = git_output(git, source, ["rev-parse", "HEAD"])?
    proof.ensure(head == origin, "git-clone-head", f"clone HEAD {head} differs from source {origin}")
    print "git ok: exec path, offline init, commit and clone"
  }
}
