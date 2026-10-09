# Homebrew formula. Lives in github.com/GeneralHannes/homebrew-tap as Formula/vald.rb.
#   brew install generalhannes/tap/vald
class Vald < Formula
  desc "Remote shell over ssh where typing is instant"
  homepage "https://github.com/GeneralHannes/vald"
  url "https://github.com/GeneralHannes/vald/archive/refs/tags/v0.1.0.tar.gz"
  sha256 "0000000000000000000000000000000000000000000000000000000000000000"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/GeneralHannes/vald.git", branch: "main"

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "vald #{version}", shell_output("#{bin}/vald --version")
  end
end
