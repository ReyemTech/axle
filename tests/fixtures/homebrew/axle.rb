class Axle < Formula
  desc "Axle (axl): self-hosted MCP server where coding agents on any machine message each other and claim tasks under renewable leases, with a live web UI"
  homepage "https://github.com/ReyemTech/axle#readme"
  version "0.1.11"
  if OS.mac?
    if Hardware::CPU.arm?
      url "https://github.com/ReyemTech/axle/releases/download/v0.1.11/axle-mcp-aarch64-apple-darwin.tar.xz"
      sha256 "b6847d1d3a518e99b9a268140435885c7f7574618888d86568b49bb5919d6643"
    end
    if Hardware::CPU.intel?
      url "https://github.com/ReyemTech/axle/releases/download/v0.1.11/axle-mcp-x86_64-apple-darwin.tar.xz"
      sha256 "50a7bbe65054965b5267c1613140a25fc6f37f649903d4ba86206571af82ec8f"
    end
  end
  if OS.linux?
    if Hardware::CPU.arm?
      url "https://github.com/ReyemTech/axle/releases/download/v0.1.11/axle-mcp-aarch64-unknown-linux-gnu.tar.xz"
      sha256 "1c05902e506b5f91133be2fd22c79d89528e63c187210d18004010a0443c3848"
    end
    if Hardware::CPU.intel?
      url "https://github.com/ReyemTech/axle/releases/download/v0.1.11/axle-mcp-x86_64-unknown-linux-gnu.tar.xz"
      sha256 "4fb8d9b7a469e013116f4d4efafa39faf0c6b633ccfcf990829057c0e0ccc1f3"
    end
  end
  license "Elastic-2.0"

  BINARY_ALIASES = {
    "aarch64-apple-darwin": {
      "axl": [
        "axl-server"
      ]
    },
    "aarch64-unknown-linux-gnu": {
      "axl": [
        "axl-server"
      ]
    },
    "x86_64-apple-darwin": {
      "axl": [
        "axl-server"
      ]
    },
    "x86_64-unknown-linux-gnu": {
      "axl": [
        "axl-server"
      ]
    }
  }

  def target_triple
    cpu = Hardware::CPU.arm? ? "aarch64" : "x86_64"
    os = OS.mac? ? "apple-darwin" : "unknown-linux-gnu"

    "#{cpu}-#{os}"
  end

  def install_binary_aliases!
    BINARY_ALIASES[target_triple.to_sym].each do |source, dests|
      dests.each do |dest|
        bin.install_symlink bin/source.to_s => dest
      end
    end
  end

  def install
    if OS.mac? && Hardware::CPU.arm?
      bin.install "axl"
    end
    if OS.mac? && Hardware::CPU.intel?
      bin.install "axl"
    end
    if OS.linux? && Hardware::CPU.arm?
      bin.install "axl"
    end
    if OS.linux? && Hardware::CPU.intel?
      bin.install "axl"
    end

    install_binary_aliases!

    # Homebrew will automatically install these, so we don't need to do that
    doc_files = Dir["README.*", "readme.*", "LICENSE", "LICENSE.*", "CHANGELOG.*"]
    leftover_contents = Dir["*"] - doc_files

    # Install any leftover files in pkgshare; these are probably config or
    # sample files.
    pkgshare.install(*leftover_contents) unless leftover_contents.empty?
  end
end
