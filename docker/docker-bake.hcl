// docker buildx bake <variant>      (default: slim)
// Variants share one Dockerfile; see the design doc's Docker section.

variable "REGISTRY" { default = "ghcr.io/yusukensanta/snowmock" }
variable "VERSION" { default = "dev" }
variable "PLATFORMS" { default = "" } // e.g. "linux/arm64"; release builds one platform per native runner
variable "LATEST" { default = "true" } // "false" for per-architecture and edge images

function "tags" {
  params = [suffix]
  result = VERSION == "dev" || LATEST != "true" ? ["${REGISTRY}:${VERSION}${suffix}"] : [
    "${REGISTRY}:${VERSION}${suffix}",
    "${REGISTRY}:${suffix == "" ? "latest" : trimprefix(suffix, "-")}",
  ]
}

target "_common" {
  context    = "."
  dockerfile = "docker/Dockerfile"
  platforms  = PLATFORMS == "" ? [] : split(",", PLATFORMS)
  labels = {
    "org.opencontainers.image.source"   = "https://github.com/yusukensanta/snowmock"
    "org.opencontainers.image.licenses" = "Apache-2.0"
    "org.opencontainers.image.version"  = VERSION
  }
}

group "default" { targets = ["slim"] }
group "all" { targets = ["slim", "dev", "record", "ci"] }

target "slim" {
  inherits = ["_common"]
  target   = "slim"
  tags     = tags("")
}

target "dev" {
  inherits = ["_common"]
  target   = "tools"
  tags     = tags("-dev")
  args = {
    WITH_NODE_SDK         = "true"
    WITH_PYTHON_CONNECTOR = "true"
    WITH_SNOW_CLI         = "true"
    WITH_TERRAFORM        = "true"
  }
}

target "record" {
  inherits = ["_common"]
  target   = "tools"
  tags     = tags("-record")
  args = {
    WITH_NODE_SDK  = "true"
    WITH_MITMPROXY = "true"
  }
}

target "ci" {
  inherits = ["_common"]
  target   = "tools"
  tags     = tags("-ci")
  args = {
    WITH_NODE_SDK         = "true"
    WITH_PYTHON_CONNECTOR = "true"
  }
}
