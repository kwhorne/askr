// A Go application as Askr runs one: a net/http server on the address Askr gives it, a
// queue worker and a release command, with nothing but the standard library. Everything
// it does goes to GO_LOG, one line each. The e2e tests build it; see crates/askr/tests/e2e.rs.
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"net"
	"net/http"
	"os"
	"os/signal"
	"strings"
	"syscall"
	"time"
)

var version string

func note(format string, args ...any) {
	f, err := os.OpenFile(os.Getenv("GO_LOG"), os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o644)
	if err != nil {
		return
	}
	defer f.Close()
	fmt.Fprintf(f, format+"\n", args...)
}

func main() {
	v, err := os.ReadFile("version")
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	version = strings.TrimSpace(string(v))
	cmd := "serve"
	if len(os.Args) > 1 {
		cmd = os.Args[1]
	}
	switch cmd {
	case "migrate":
		note("migrate %s", version)
	case "work":
		note("work %s %d start", version, os.Getpid())
		stop := make(chan os.Signal, 1)
		signal.Notify(stop, syscall.SIGTERM)
		<-stop
		note("work %s %d stop", version, os.Getpid())
	case "serve":
		serve(os.Args[2:])
	default:
		fmt.Fprintf(os.Stderr, "unknown command %q\n", cmd)
		os.Exit(2)
	}
}

func serve(args []string) {
	fs := flag.NewFlagSet("serve", flag.ExitOnError)
	addr := fs.String("addr", "", "host:port to listen on")
	fs.Parse(args)
	// Askr says where more than once here: in the arguments, in HOST/PORT, and in ADDR
	// when addr_env names it. They must agree.
	if env := net.JoinHostPort(os.Getenv("HOST"), os.Getenv("PORT")); *addr != env {
		note("serve %s: -addr %q but HOST:PORT %q", version, *addr, env)
		os.Exit(1)
	}
	if env, ok := os.LookupEnv("ADDR"); ok && env != *addr {
		note("serve %s: -addr %q but ADDR %q", version, *addr, env)
		os.Exit(1)
	}

	mux := http.NewServeMux()
	mux.HandleFunc("/healthz", func(w http.ResponseWriter, r *http.Request) {
		note("healthz %s", version)
		fmt.Fprint(w, "ok")
	})
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		// Laravel's /up included: an answer that isn't health_path is a 500, so a probe
		// that asked anything else would never find this build up.
		if r.URL.Path != "/" {
			http.Error(w, "no such page", http.StatusInternalServerError)
			return
		}
		fmt.Fprintf(w, "go version=%s pid=%d", version, os.Getpid())
	})
	mux.HandleFunc("/env/{name}", func(w http.ResponseWriter, r *http.Request) {
		fmt.Fprint(w, os.Getenv(r.PathValue("name")))
	})
	mux.HandleFunc("/slow", func(w http.ResponseWriter, r *http.Request) {
		time.Sleep(2 * time.Second)
		fmt.Fprintf(w, "slow done by %s", version)
	})
	mux.HandleFunc("/write/{path...}", func(w http.ResponseWriter, r *http.Request) {
		if err := os.WriteFile(r.PathValue("path"), []byte("x"), 0o644); err != nil {
			fmt.Fprint(w, "denied")
			return
		}
		fmt.Fprint(w, "wrote")
	})
	mux.HandleFunc("/dial/{port}", func(w http.ResponseWriter, r *http.Request) {
		c, err := net.DialTimeout("tcp", net.JoinHostPort("127.0.0.1", r.PathValue("port")), 2*time.Second)
		if err != nil {
			fmt.Fprint(w, "refused")
			return
		}
		c.Close()
		fmt.Fprint(w, "connected")
	})

	srv := &http.Server{Addr: *addr, Handler: mux}
	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGTERM)
	defer stop()
	drained := make(chan struct{})
	go func() {
		<-ctx.Done()
		// What it holds, it finishes: Askr's drain is the deadline.
		shut, cancel := context.WithTimeout(context.Background(), 20*time.Second)
		defer cancel()
		srv.Shutdown(shut)
		close(drained)
	}()
	note("serve %s %d", version, os.Getpid())
	if err := srv.ListenAndServe(); err != nil && !errors.Is(err, http.ErrServerClosed) {
		note("serve %s: %v", version, err)
		os.Exit(1)
	}
	// ListenAndServe returns the moment Shutdown begins; the requests in flight finish after.
	<-drained
	note("serve %s %d stop", version, os.Getpid())
}
