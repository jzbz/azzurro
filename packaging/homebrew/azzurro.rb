cask "azzurro" do
  version "0.1.0"
  sha256 "0000000000000000000000000000000000000000000000000000000000000000"

  url "https://github.com/jzbz/azzurro/releases/download/v#{version}/azzurro-v#{version}-macos-universal.zip"
  name "Azzurro"
  desc "Control BluOS players"
  homepage "https://azzurro.blue/"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on :macos

  app "Azzurro.app"

  zap trash: [
    "~/Library/Application Support/azzurro",
    "~/Library/Caches/azzurro",
    "~/Library/Saved Application State/blue.azzurro.Azzurro.savedState",
  ]
end
