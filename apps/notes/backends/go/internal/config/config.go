// Package config reads the backend's settings from the environment.
package config

import (
	"fmt"
	"os"
	"path/filepath"
	"runtime"
)

// Config is everything the backend is told from outside.
type Config struct {
	// Port is the port to listen on, on 127.0.0.1.
	Port string
	// OwlURL is where the Owl server is.
	OwlURL string
	// OwlToken is the bearer token the Owl server expects.
	OwlToken string
	// App is the apps/notes folder: queries.oql, seed.json and web/dist.
	App string
}

// Load reads PORT, OWL_URL, OWL_TOKEN and NOTES_APP, with a default for
// each. The default token is a made-up value for a server on your own
// machine.
func Load() (Config, error) {
	config := Config{
		Port:     env("PORT", "8713"),
		OwlURL:   env("OWL_URL", "http://127.0.0.1:7979"),
		OwlToken: env("OWL_TOKEN", "notes-dev-token"),
		App:      os.Getenv("NOTES_APP"),
	}
	if config.App == "" {
		found, err := findApp()
		if err != nil {
			return config, err
		}
		config.App = found
	}
	app, err := filepath.Abs(config.App)
	if err != nil {
		return config, err
	}
	config.App = app
	return config, nil
}

func env(name, fallback string) string {
	if value := os.Getenv(name); value != "" {
		return value
	}
	return fallback
}

// findApp looks for the apps/notes folder, which is the one that holds
// queries.oql. It tries the place this source file was built from, then
// two folders above the program, then two above the working directory.
func findApp() (string, error) {
	var candidates []string
	if _, source, _, ok := runtime.Caller(0); ok {
		// This file is backends/go/internal/config/config.go.
		candidates = append(candidates, filepath.Join(filepath.Dir(source), "..", "..", "..", ".."))
	}
	if program, err := os.Executable(); err == nil {
		candidates = append(candidates, filepath.Join(filepath.Dir(program), "..", ".."))
	}
	candidates = append(candidates, filepath.Join("..", ".."))
	for _, candidate := range candidates {
		if _, err := os.Stat(filepath.Join(candidate, "queries.oql")); err == nil {
			return candidate, nil
		}
	}
	return "", fmt.Errorf("the apps/notes folder was not found: set NOTES_APP to it")
}
