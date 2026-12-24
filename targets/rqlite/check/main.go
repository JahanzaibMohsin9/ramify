// rqcheck gives rqlite work and then asks whether its promises were kept. As Ramify wants it, it ends with 0 for a
// promise kept, 1 for one broken, and 2 when it cannot tell.
//
// Every piece of work is one transaction: it adds a row to "kept" and one to the count of its writer in "counts". The
// row has no key that would refuse a second one alike. So a transaction that was applied by half, or twice, shows as a
// count that is not the number of rows.
package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math/rand"
	"net/http"
	"os"
	"strconv"
	"strings"
	"sync"
	"time"
)

const (
	patient = 60 * time.Second
	pause   = 10 * time.Millisecond
)

type answer struct {
	Results []struct {
		Error  string  `json:"error"`
		Values [][]any `json:"values"`
	} `json:"results"`
	Error string `json:"error"`
}

func end(code int, format string, args ...any) {
	fmt.Printf(format+"\n", args...)
	os.Exit(code)
}

// ask sends statements to one node. An error says nothing about whether they took effect.
func ask(client *http.Client, address, path string, statements ...[]any) (*answer, error) {
	body, err := json.Marshal(statements)
	if err != nil {
		return nil, err
	}
	reply, err := client.Post("http://"+address+path, "application/json", bytes.NewReader(body))
	if err != nil {
		return nil, err
	}
	defer reply.Body.Close()
	text, err := io.ReadAll(reply.Body)
	if err != nil {
		return nil, err
	}
	if reply.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("%s: %s", reply.Status, strings.TrimSpace(string(text)))
	}
	decoder := json.NewDecoder(bytes.NewReader(text))
	decoder.UseNumber()
	var said answer
	if err := decoder.Decode(&said); err != nil {
		return nil, err
	}
	if said.Error != "" {
		return nil, errors.New(said.Error)
	}
	if len(said.Results) != len(statements) {
		return nil, fmt.Errorf("%d answers to %d statements", len(said.Results), len(statements))
	}
	for _, result := range said.Results {
		if result.Error != "" {
			return nil, errors.New(result.Error)
		}
	}
	return &said, nil
}

func execute(client *http.Client, address string, statements ...[]any) error {
	_, err := ask(client, address, "/db/execute?transaction&timeout=2s", statements...)
	return err
}

// local reads what this very node holds, whatever the others do.
func local(address, statement string) ([][]any, error) {
	said, err := ask(&http.Client{Timeout: 20 * time.Second}, address, "/db/query?level=none", []any{statement})
	if err != nil {
		return nil, err
	}
	return said.Results[0].Values, nil
}

func number(rows [][]any) (int64, error) {
	if len(rows) != 1 || len(rows[0]) != 1 {
		return 0, fmt.Errorf("not one number: %v", rows)
	}
	return strconv.ParseInt(fmt.Sprint(rows[0][0]), 10, 64)
}

func load(address string, writers int, name, file string) {
	client := &http.Client{Timeout: 3 * time.Second}
	for execute(client, address,
		[]any{"CREATE TABLE IF NOT EXISTS kept (id INTEGER PRIMARY KEY, writer TEXT, count INTEGER, padding TEXT)"},
		[]any{"CREATE TABLE IF NOT EXISTS counts (writer TEXT PRIMARY KEY, rows INTEGER)"},
		[]any{"CREATE TABLE IF NOT EXISTS marks (mark TEXT PRIMARY KEY)"}) != nil {
		time.Sleep(200 * time.Millisecond)
	}
	// What an earlier life of this program was told still holds.
	note, err := read(file)
	if err != nil {
		note = map[string][]int64{}
	}
	var lock sync.Mutex
	life := rand.Int63()
	for one := range writers {
		writer := fmt.Sprintf("%s/%x/%d", name, life, one)
		go func() {
			client := &http.Client{Timeout: 3 * time.Second}
			padding := strings.Repeat("p", 20+one*200)
			for count := int64(1); ; count++ {
				err := execute(client, address,
					[]any{"INSERT INTO kept (writer, count, padding) VALUES (?, ?, ?)", writer, count, padding},
					[]any{"INSERT INTO counts VALUES (?, 1) ON CONFLICT (writer) DO UPDATE SET rows = rows + 1", writer})
				if err == nil {
					lock.Lock()
					note[writer] = append(note[writer], count)
					lock.Unlock()
				}
				// Paced, so that many clusters share a host without starving each other.
				time.Sleep(pause)
			}
		}()
	}
	for ; ; time.Sleep(50 * time.Millisecond) {
		lock.Lock()
		text, _ := json.Marshal(note)
		lock.Unlock()
		_ = write(file, text)
	}
}

// write puts the note in place whole, and on the disk, so that it outlives a power cut.
func write(file string, text []byte) error {
	next, err := os.Create(file + ".new")
	if err != nil {
		return err
	}
	_, err = next.Write(text)
	if err = errors.Join(err, next.Sync(), next.Close()); err != nil {
		return err
	}
	return os.Rename(file+".new", file)
}

func read(file string) (map[string][]int64, error) {
	text, err := os.ReadFile(file)
	if err != nil {
		return nil, err
	}
	var note map[string][]int64
	return note, json.Unmarshal(text, &note)
}

// settle makes a mark through the log and waits until every node has it: what was agreed before the mark is then there
// too, or is never going to be.
func settle(addresses []string) {
	client, mark := &http.Client{Timeout: 5 * time.Second}, fmt.Sprintf("%x", rand.Int63())
	started, last := time.Now(), errors.New("nobody was asked")
	for made := false; !made; time.Sleep(200 * time.Millisecond) {
		for _, address := range addresses {
			if last = execute(client, address, []any{"INSERT OR IGNORE INTO marks VALUES (?)", mark}); last == nil {
				made = true
				break
			}
		}
		if !made && time.Since(started) > patient {
			end(2, "no node takes a write: %v", last)
		}
	}
	for _, address := range addresses {
		for started := time.Now(); ; time.Sleep(200 * time.Millisecond) {
			rows, err := local(address, "SELECT count(*) FROM marks WHERE mark = '"+mark+"'")
			if err == nil {
				var there int64
				if there, err = number(rows); there == 1 {
					break
				}
			}
			if time.Since(started) > patient {
				end(2, "%s has not come to a mark that was agreed %v ago (%v)", address, patient, err)
			}
		}
	}
}

func same(addresses []string) {
	settle(addresses)
	sums := make([]string, len(addresses))
	for i, address := range addresses {
		hash := sha256.New()
		for _, table := range []string{"kept ORDER BY id", "counts ORDER BY writer", "marks ORDER BY mark"} {
			rows, err := local(address, "SELECT * FROM "+table)
			if err != nil {
				end(2, "cannot read %s: %v", address, err)
			}
			_ = json.NewEncoder(hash).Encode(rows)
		}
		whole, err := local(address, "SELECT group_concat(integrity_check) FROM pragma_integrity_check")
		if err != nil {
			end(2, "cannot check %s: %v", address, err)
		}
		if said := fmt.Sprint(whole); said != "[[ok]]" {
			end(1, "%s has a database that is not whole: %.300s", address, said)
		}
		sums[i] = fmt.Sprintf("%x", hash.Sum(nil)[:6])
	}
	for i, sum := range sums {
		if sum != sums[0] {
			end(1, "members differ: %s has %s, %s has %s", addresses[0], sums[0], addresses[i], sum)
		}
	}
	end(0, "all members hold the same, %s", sums[0])
}

func kept(addresses []string, file string) {
	note, err := read(file)
	if err != nil {
		end(2, "nothing to go by is noted here: %v", err)
	}
	settle(addresses)
	acknowledged := 0
	for _, address := range addresses {
		rows, err := local(address, "SELECT writer, count FROM kept")
		if err != nil {
			end(2, "cannot read %s: %v", address, err)
		}
		there := map[string]int{}
		for _, row := range rows {
			there[fmt.Sprint(row[0], " ", row[1])]++
		}
		acknowledged = 0
		var gone []string
		for writer, counts := range note {
			for _, count := range counts {
				acknowledged++
				if key := fmt.Sprint(writer, " ", count); there[key] == 0 {
					gone = append(gone, key)
				}
			}
		}
		if len(gone) > 0 {
			end(1, "%s has lost %d of %d acknowledged writes, such as %s", address, len(gone), acknowledged, gone[0])
		}
		for key, times := range there {
			if times > 1 {
				end(1, "%s has one write %d times: %s", address, times, key)
			}
		}
		wrong, err := local(address, "SELECT writer, rows, (SELECT count(*) FROM kept WHERE kept.writer = counts.writer) AS have FROM counts WHERE rows <> have")
		if err != nil {
			end(2, "cannot count at %s: %v", address, err)
		}
		if len(wrong) > 0 {
			end(1, "%s has transactions applied by half: a writer, its count, and its rows: %v", address, wrong[0])
		}
	}
	if acknowledged == 0 {
		end(2, "no write was acknowledged, so there is nothing to check")
	}
	end(0, "all %d acknowledged writes are on every member, once", acknowledged)
}

func main() {
	args := os.Args[1:]
	switch {
	case len(args) == 5 && args[0] == "load":
		writers, err := strconv.Atoi(args[2])
		if err != nil {
			end(2, "%q is not a number of writers", args[2])
		}
		load(args[1], writers, args[3], args[4])
	case len(args) == 2 && args[0] == "same":
		same(strings.Split(args[1], ","))
	case len(args) == 3 && args[0] == "kept":
		kept(strings.Split(args[1], ","), args[2])
	default:
		end(2, "usage: rqcheck load ADDRESS WRITERS NAME FILE | same ADDRESSES | kept ADDRESSES FILE")
	}
}
