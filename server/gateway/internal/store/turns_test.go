package store

import (
	"fmt"
	"strings"
	"testing"
)

// words lays out "text" from start, one word every 300 ms.
func words(channel int16, start int, text string) []TranscriptTurn {
	var out []TranscriptTurn
	for i, w := range strings.Fields(text) {
		out = append(out, TranscriptTurn{
			Channel: channel, StartMS: start + i*300, EndMS: start + i*300 + 300, Text: w,
		})
	}
	return out
}

func TestWordsAreShownAsTurns(t *testing.T) {
	far := append(words(0, 0, "Hello who is this"), words(0, 5_300, "Yes")...)
	near := append(words(1, 1_500, "My name is Ravi"), words(1, 3_800, "Is that Mr Kumar")...)
	// 200 ms after the borrower's "Yes", and only 700 ms after the question ended.
	near = append(near, words(1, 5_800, "Good")...)
	// Both at once.
	far = append(far, words(0, 20_000, "listen to me please")...)
	near = append(near, words(1, 20_100, "no you listen")...)

	var got []string
	for _, turn := range turnsFromWords([][]TranscriptTurn{far, near}) {
		got = append(got, fmt.Sprintf("%d %d-%d %s", turn.Channel, turn.StartMS, turn.EndMS, turn.Text))
	}
	want := []string{
		"0 0-1200 Hello who is this",
		"1 1500-2700 My name is Ravi",
		"1 3800-5000 Is that Mr Kumar",
		"0 5300-5600 Yes",
		"1 5800-6100 Good",
		"0 20000-21200 listen to me please",
		"1 20100-21000 no you listen",
	}
	if strings.Join(got, "\n") != strings.Join(want, "\n") {
		t.Fatalf("got:\n%s\nwant:\n%s", strings.Join(got, "\n"), strings.Join(want, "\n"))
	}
	if got := turnsFromWords(nil); got == nil || len(got) != 0 {
		t.Fatal("no transcript is an empty list, which the contract promises, and not null")
	}
}
