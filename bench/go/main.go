// The same routes as src/app.ts, with chi and a pure-Go SQLite (static binary).
package main

import (
	"database/sql"
	"encoding/json"
	"log"
	"net/http"
	"os"
	"strconv"

	"github.com/go-chi/chi/v5"
	_ "modernc.org/sqlite"
)

type item struct {
	ID   int    `json:"id"`
	Name string `json:"name"`
}

func reply(w http.ResponseWriter, v any) {
	w.Header().Set("Content-Type", "application/json")
	json.NewEncoder(w).Encode(v)
}

func main() {
	db, err := sql.Open("sqlite", os.Getenv("DB_PATH"))
	if err != nil {
		log.Fatal(err)
	}
	// One connection, like the single synchronous handle of the JS servers.
	db.SetMaxOpenConns(1)
	if _, err := db.Exec(`PRAGMA journal_mode=WAL;
		CREATE TABLE IF NOT EXISTS items(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
		INSERT OR IGNORE INTO items(id, name) VALUES (1,'one'),(2,'two'),(3,'three')`); err != nil {
		log.Fatal(err)
	}
	selectItem, err := db.Prepare("SELECT id, name FROM items WHERE id = ?")
	if err != nil {
		log.Fatal(err)
	}

	r := chi.NewRouter()
	r.Get("/", func(w http.ResponseWriter, _ *http.Request) { reply(w, map[string]bool{"ok": true}) })
	r.Get("/users/{id}", func(w http.ResponseWriter, req *http.Request) {
		var q *string
		if query := req.URL.Query(); query.Has("q") {
			value := query.Get("q")
			q = &value
		}
		reply(w, map[string]any{"id": chi.URLParam(req, "id"), "q": q})
	})
	r.Post("/echo", func(w http.ResponseWriter, req *http.Request) {
		var body any
		if err := json.NewDecoder(req.Body).Decode(&body); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		reply(w, body)
	})
	r.Get("/db/{id}", func(w http.ResponseWriter, req *http.Request) {
		id, _ := strconv.Atoi(chi.URLParam(req, "id"))
		var row item
		switch err := selectItem.QueryRow(id).Scan(&row.ID, &row.Name); err {
		case nil:
			reply(w, row)
		case sql.ErrNoRows:
			reply(w, nil)
		default:
			http.Error(w, err.Error(), http.StatusInternalServerError)
		}
	})
	log.Fatal(http.ListenAndServe("127.0.0.1:"+os.Getenv("PORT"), r))
}
