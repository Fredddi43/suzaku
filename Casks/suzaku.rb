cask "suzaku" do
  version "0.1.0"
  sha256 "028f060424793f89bb08d0d15adc046410a3f1ef0750d725a0f23fd9787c071b"

  url "https://github.com/Fredddi43/suzaku/releases/download/v#{version}/Suzaku-#{version}-macos-arm64-unnotarized.dmg"
  name "Suzaku"
  desc "Local media organizer and viewer for large libraries"
  homepage "https://fredddi43.github.io/suzaku/"

  auto_updates true
  depends_on arch: :arm64
  depends_on macos: ">= :ventura"

  app "Suzaku.app"
  binary "#{appdir}/Suzaku.app/Contents/MacOS/suzaku-cli"
  binary "#{appdir}/Suzaku.app/Contents/MacOS/suzakud"
end
