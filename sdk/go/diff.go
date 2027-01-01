package buckle

import (
	"encoding/json"
	"slices"
	"strings"
)

// Around a change, this many lines show where it is.
const around = 3

// Diff shows how after differs from before, line by line, for Step.Diff. It is
// empty when they are the same.
func Diff(before, after string) string {
	if before == after {
		return ""
	}
	a, b := lines(before), lines(after)
	if slices.Equal(a, b) {
		// Only the end of the last line differs.
		if strings.HasSuffix(after, "\n") {
			return "+(a newline at the end)\n"
		}
		return "-(a newline at the end)\n"
	}
	if len(a)*len(b) > 4_000_000 {
		// Too long to compare: all of it goes, and comes.
		all := func(sign string, lines []string) string {
			if len(lines) == 0 {
				return ""
			}
			return sign + strings.Join(lines, "\n"+sign) + "\n"
		}
		return all("-", a) + all("+", b)
	}
	// The length of what a[i:] and b[j:] have in common.
	common := make([][]int, len(a)+1)
	for i := range common {
		common[i] = make([]int, len(b)+1)
	}
	for i := len(a) - 1; i >= 0; i-- {
		for j := len(b) - 1; j >= 0; j-- {
			if a[i] == b[j] {
				common[i][j] = common[i+1][j+1] + 1
			} else {
				common[i][j] = max(common[i+1][j], common[i][j+1])
			}
		}
	}
	var all []string
	i, j := 0, 0
	for i < len(a) || j < len(b) {
		switch {
		case i < len(a) && j < len(b) && a[i] == b[j]:
			all = append(all, " "+a[i])
			i, j = i+1, j+1
		case j == len(b) || i < len(a) && common[i+1][j] >= common[i][j+1]:
			all = append(all, "-"+a[i])
			i++
		default:
			all = append(all, "+"+b[j])
			j++
		}
	}
	return near(all)
}

// near is the changes of a diff with the lines around them.
func near(all []string) string {
	shown := make([]bool, len(all))
	for i, line := range all {
		if line[0] != ' ' {
			for k := max(0, i-around); k <= min(len(all)-1, i+around); k++ {
				shown[k] = true
			}
		}
	}
	var out strings.Builder
	for i, line := range all {
		if shown[i] {
			out.WriteString(line + "\n")
		} else if i == 0 || shown[i-1] {
			out.WriteString(" …\n")
		}
	}
	return out.String()
}

func lines(text string) []string {
	if text == "" {
		return nil
	}
	return strings.Split(strings.TrimSuffix(text, "\n"), "\n")
}

// JSON is v as indented JSON, to Diff. Keys are in order, so the same value
// always reads the same. It is empty for nil.
func JSON(v any) string {
	if v == nil {
		return ""
	}
	var out strings.Builder
	// People read it, so that & stays &.
	e := json.NewEncoder(&out)
	e.SetEscapeHTML(false)
	e.SetIndent("", "  ")
	if err := e.Encode(v); err != nil {
		return err.Error()
	}
	return strings.TrimSuffix(out.String(), "\n")
}
