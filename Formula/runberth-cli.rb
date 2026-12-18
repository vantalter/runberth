class RunberthCli < Formula
  desc "Manage self-hosted GitHub Actions runners over SSH"
  homepage "https://github.com/vantalter/runberth"
  url "https://github.com/vantalter/runberth.git",
      tag:      "v0.3.3",
      revision: "ed588d8ee30cc78a0768df79cad1834b3f31671a"
  license "MIT"

  depends_on "rust" => :build

  def fetch
    system "cargo", "fetch", *std_cargo_fetch_args
  end

  def install
    # The root package is the VPS server. The app without its tray is the client.
    system "cargo", "install", *std_cargo_args(path: "app"), "--no-default-features", "--no-track"
    mv bin/"runberth-app", bin/"runberth"
  end

  test do
    assert_equal "runberth #{version}", shell_output("#{bin}/runberth --version").strip
    assert_includes shell_output("#{bin}/runberth config --help"), "Usage: runberth config"
  end
end
