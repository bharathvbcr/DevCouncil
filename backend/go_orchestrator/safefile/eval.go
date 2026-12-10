package safefile

import "strings"

// normalizeWindowsFinalPath strips Windows extended-length and NT object
// manager prefixes (\\?\UNC\, \??\UNC\, \\?\, \??\) returned by
// GetFinalPathNameByHandleW or reparse-point buffers so callers such as
// filepath.Rel compare root and candidate paths in a uniform DOS/UNC form.
func normalizeWindowsFinalPath(p string) string {
	for _, uncPrefix := range []string{`\\?\UNC\`, `\??\UNC\`} {
		if len(p) >= len(uncPrefix) && strings.EqualFold(p[:len(uncPrefix)], uncPrefix) {
			return `\\` + p[len(uncPrefix):]
		}
	}
	for _, extPrefix := range []string{`\\?\`, `\??\`} {
		if strings.HasPrefix(p, extPrefix) {
			return p[len(extPrefix):]
		}
	}
	return p
}
