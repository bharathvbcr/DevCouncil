package devmap

// HostContractVersion is the DevMap host contract version required by this
// client. v2 guarantees structured completeness records, top-level shared
// envelope deduplication, atomic snapshot metadata on every MCP response,
// and all 14 query kinds over warm MCP.
const HostContractVersion = 2

// ContentBearingKeys mirrors devmap_query::model::CONTENT_BEARING_KEYS:
// JSON keys in any DevMap answer whose string values are text copied out of
// a repository file. Embedding hosts that enforce a read gate (such as Manvi)
// must treat values under these keys as file content, except edge provenance
// at evidence.source when its value is a known ResolutionSource.
var ContentBearingKeys = []string{
	"source",
	"source_span",
	"source_indent",
	"signature",
	"value",
	"receiver",
	"was",
}

// IsResolutionSource reports whether value is a DevMap ResolutionSource
// provenance token ("Resolver", "Stored", or "Reconstructed") rather than
// repository file text.
func IsResolutionSource(value string) bool {
	switch value {
	case "Resolver", "Stored", "Reconstructed":
		return true
	default:
		return false
	}
}

// IsContentBearingKey reports whether key under parent carries repository file
// text according to the shared CONTENT_BEARING_KEYS contract.
func IsContentBearingKey(parent, key, value string) bool {
	if parent == "evidence" && key == "source" && IsResolutionSource(value) {
		return false
	}
	for _, k := range ContentBearingKeys {
		if k == key {
			return true
		}
	}
	return false
}
