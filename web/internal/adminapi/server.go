// SPDX-FileCopyrightText: 2026 Blair Hamilton
// SPDX-License-Identifier: GPL-2.0-or-later

package adminapi

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"regexp"
	"strings"
	"sync"

	"github.com/go-sql-driver/mysql"

	"github.com/ForeverCoreProject/ForeverLauncher/web/internal/accounts"
	"github.com/ForeverCoreProject/ForeverLauncher/web/internal/closer"
	"github.com/ForeverCoreProject/ForeverLauncher/web/internal/logsafe"
	"github.com/ForeverCoreProject/ForeverLauncher/web/internal/py"
	"github.com/ForeverCoreProject/ForeverLauncher/web/internal/pyjson"
	"github.com/ForeverCoreProject/ForeverLauncher/web/internal/soap"
)

// The sign-up's rules, which an account created here follows too.
var (
	emailRE    = regexp.MustCompile(`^[A-Za-z0-9._%+-]{1,64}@[A-Za-z0-9.-]{1,190}\.[A-Za-z]{2,24}\z`)
	passwordRE = regexp.MustCompile(`^[\x21-\x7E]{8,64}\z`)
	// "Battle.net account created: <email> with game account <id>#1"
	gameAccountRE = regexp.MustCompile(`game account ([^` + py.SpaceClass + `]+)`)
)

// Me is GET /api/admin/me.
func (a *API) Me(r *http.Request) (int, any, error) {
	admin, err := a.Authenticate(r)
	if err != nil {
		return 0, nil, err
	}
	list := make([]any, len(admin.Accounts))
	for i, g := range admin.Accounts {
		list[i] = g
	}
	return http.StatusOK, pyjson.Obj("admin", true, "accounts", list), nil
}

// AccountMe is GET /api/account/me: the caller's own BattleTag, "" when it has none, for the launcher to name the
// account.
func (a *API) AccountMe(r *http.Request) (int, any, error) {
	id, _, err := a.AuthenticatePlayer(r)
	if err != nil {
		return 0, nil, err
	}
	tag, err := a.battleTag(r.Context(), id)
	if err != nil {
		return 0, nil, databaseDown("account", err)
	}
	return http.StatusOK, pyjson.Obj("battleTag", tag), nil
}

// AccountWallet returns the existing shop points of an owned game account. When the launcher does not know the
// name yet, it can omit it to use the first game account. A new game account may not have a shop points row yet.
func (a *API) AccountWallet(r *http.Request) (int, any, error) {
	id, _, err := a.AuthenticatePlayer(r)
	if err != nil {
		return 0, nil, err
	}
	gameAccount := r.URL.Query().Get("gameAccount")
	var balance uint32
	err = a.DB.QueryRowContext(r.Context(), `
		SELECT COALESCE(p.Points, 0)
		FROM auth.account AS a
		LEFT JOIN auth.account_shop_points AS p ON p.AccountID = a.id
		WHERE a.battlenet_account = ? AND (? = '' OR a.username = ?)
		ORDER BY a.id LIMIT 1`, id, gameAccount, gameAccount).Scan(&balance)
	if errors.Is(err, sql.ErrNoRows) {
		return 0, nil, fail(http.StatusNotFound, "game_account_not_found")
	}
	if err != nil {
		return 0, nil, databaseDown("shop balance", err)
	}
	return http.StatusOK, pyjson.Obj("balance", int64(balance)), nil
}

// programmingError is the MySQL errors pymysql raised as ProgrammingError (pymysql.err.error_map): a query the server
// does not understand, such as one naming a table it does not have.
func programmingError(err error) bool {
	var my *mysql.MySQLError
	if !errors.As(err, &my) {
		return false
	}
	switch my.Number {
	case 1007, 1149, 1064, 1146, 1102, 1103, 1110, 1111, 1112, 1113, 1179, 1166:
		return true
	}
	return false
}

func names(rows *sql.Rows) ([]string, error) {
	defer func() { closer.Check(rows.Close()) }()
	out := []string{}
	for rows.Next() {
		var name sql.NullString
		if err := rows.Scan(&name); err != nil {
			return nil, err
		}
		out = append(out, pyStr(name))
	}
	return out, rows.Err()
}

// onlinePlayers is the names of the real players online and the number of bots online.
func (a *API) onlinePlayers(ctx context.Context) ([]string, int, error) {
	conn, err := a.DB.Conn(ctx)
	if err != nil {
		return nil, 0, err
	}
	defer func() { closer.Check(conn.Close()) }()
	var total int
	if cerr := conn.QueryRowContext(ctx, "SELECT COUNT(*) FROM characters.characters WHERE online = 1").
		Scan(&total); cerr != nil {
		return nil, 0, cerr
	}
	realSQL := func(bots string) string {
		return "SELECT c.name FROM characters.characters c LEFT JOIN auth.account a ON a.id = c.account " +
			"WHERE c.online = 1 AND c.account <> ? AND COALESCE(a.email, '') NOT LIKE ? " + bots + " ORDER BY c.name"
	}
	args := []any{accounts.AHBotAccount, "%" + accounts.BotEmailSuffix}
	rows, err := conn.QueryContext(ctx,
		realSQL("AND c.account NOT IN (SELECT account_id FROM characters.playerbot_v2_account)"), args...)
	if programmingError(err) {
		// no playerbot module on this server: the bot e-mail suffix is all there is to go by
		rows, err = conn.QueryContext(ctx, realSQL(""), args...)
	}
	if err != nil {
		return nil, 0, err
	}
	found, err := names(rows)
	if err != nil {
		return nil, 0, err
	}
	return found, max(total-len(found), 0), nil
}

func (a *API) realmName(ctx context.Context) string {
	var name sql.NullString
	err := a.DB.QueryRowContext(ctx, "SELECT name FROM auth.realmlist ORDER BY id LIMIT 1").Scan(&name)
	if err != nil {
		return a.cfg.ServerName
	}
	return pyStr(name)
}

func (a *API) tcpComponent(ctx context.Context, name, host string, port int) *pyjson.Object {
	c := component(name)
	if a.PortOpen(ctx, host, port) {
		c.Set("state", "running")
		c.Set("ready", true)
		c.Set("replicas", 1)
	}
	return c
}

// Status is GET /api/admin/status.
func (a *API) Status(r *http.Request) (int, any, error) {
	if _, err := a.Authenticate(r); err != nil {
		return 0, nil, err
	}
	ctx := r.Context()
	kube := inCluster()
	list := make([]any, len(components))
	errs := make([]error, len(components))
	var players []string
	var bots int
	var online bool
	var realm string
	var wg sync.WaitGroup
	for i, name := range components {
		wg.Go(func() {
			switch {
			case kube:
				list[i], errs[i] = a.kubeComponent(ctx, name)
			case name == worldserver:
				list[i] = a.tcpComponent(ctx, name, a.cfg.WorldHost, a.cfg.WorldPort)
			default:
				list[i] = a.tcpComponent(ctx, name, a.cfg.BNetHost, a.cfg.BNetPort)
			}
		})
	}
	wg.Go(func() {
		var err error
		if players, bots, err = a.onlinePlayers(ctx); err != nil {
			slog.Warn("admin status: players query failed", "error", logsafe.Clean(err.Error()))
			players, bots = []string{}, 0
		}
	})
	wg.Go(func() { online = a.WorldOnline(ctx) })
	wg.Go(func() { realm = a.realmName(ctx) })
	wg.Wait()
	if err := errors.Join(errs...); err != nil {
		return 0, nil, err
	}
	orchestrator := "none"
	if kube {
		orchestrator = "kubernetes"
	}
	return http.StatusOK, pyjson.Obj(
		"orchestrator", orchestrator,
		"components", list,
		"players_online", len(players),
		"players", strs(players),
		"bots_online", bots,
		"realm", pyjson.Obj("name", realm, "online", online),
	), nil
}

func strs(s []string) []any {
	out := make([]any, len(s))
	for i, v := range s {
		out[i] = v
	}
	return out
}

var actions = []string{actStart, actStop, "restart"}

func oneOf(v any, choices ...string) bool {
	for _, c := range choices {
		if eqStr(v, c) {
			return true
		}
	}
	return false
}

// Server is POST /api/admin/server: start, stop or restart worldserver, bnetserver or both. It refuses to touch the
// worldserver while players are online unless forced.
func (a *API) Server(r *http.Request) (int, any, error) {
	admin, err := a.Authenticate(r)
	if err != nil {
		return 0, nil, err
	}
	body, err := jsonBody(r)
	if err != nil {
		return 0, nil, err
	}
	action, component := pyjson.Get(body, "action"), pyjson.Get(body, "component")
	force := orDefault(body, "force", false)
	forced, isBool := force.(bool)
	if !oneOf(action, actions...) || !oneOf(component, worldserver, bnetserver, everything) || !isBool {
		return 0, nil, fail(http.StatusBadRequest, "bad_request")
	}
	if !inCluster() {
		return 0, nil, fail(http.StatusNotImplemented, "not_supported")
	}
	act, comp := pyjson.Text(action), pyjson.Text(component)
	targets := []string{comp}
	if comp == everything {
		targets = components
	}
	if (comp == everything || comp == worldserver) && !forced {
		players, _, err := a.onlinePlayers(r.Context())
		if err != nil {
			return 0, nil, fail(http.StatusServiceUnavailable, "database_unavailable")
		}
		if len(players) > 0 {
			slog.Info("admin action refused, players online", "admin", logsafe.Clean(admin.String()),
				"action", logsafe.Clean(act), "component", logsafe.Clean(comp),
				"players", logsafe.Clean(strings.Join(players, ", ")))
			return 0, nil, fail(http.StatusConflict, "players_online", "players", strs(players))
		}
	}
	slog.Info("admin action", "admin", logsafe.Clean(admin.String()), "action", logsafe.Clean(act),
		"component", logsafe.Clean(comp), "force", forced)
	for _, name := range targets {
		if err := a.act(r.Context(), act, name); err != nil {
			if _, ok := kubeStatus(err); !ok {
				return 0, nil, err
			}
			slog.Warn("admin action failed", "admin", logsafe.Clean(admin.String()), "action", logsafe.Clean(act),
				"component", logsafe.Clean(comp), "error", logsafe.Clean(err.Error()))
			return 0, nil, fail(http.StatusBadGateway, "orchestrator_error")
		}
	}
	return http.StatusAccepted, pyjson.Obj("ok", true), nil
}

// isInt is isinstance(v, int) and not isinstance(v, bool) for a decoded value.
func isInt(v any) bool {
	n, ok := v.(json.Number)
	return ok && pyjson.IsInt(n)
}

// soapText is str(ex) of the Python website's SoapError.
func soapText(err error) string {
	var se *soap.Error
	if errors.As(err, &se) {
		return se.Msg
	}
	return err.Error()
}

// CreateAccount is POST /api/admin/accounts: a Battle.net account, and its game account's level on every realm.
func (a *API) CreateAccount(r *http.Request) (int, any, error) {
	admin, err := a.Authenticate(r)
	if err != nil {
		return 0, nil, err
	}
	body, err := jsonBody(r)
	if err != nil {
		return 0, nil, err
	}
	emailV, passwordV := pyjson.Get(body, "email"), pyjson.Get(body, "password")
	securityV := orDefault(body, "security", json.Number("0"))
	email, ok := emailV.(string)
	if !ok || !emailRE.MatchString(py.Strip(email)) || py.Len(email) > 320 {
		return 0, nil, fail(http.StatusBadRequest, "invalid_email")
	}
	email = py.Strip(email)
	password, ok := passwordV.(string)
	if !ok || !passwordRE.MatchString(password) {
		return 0, nil, fail(http.StatusBadRequest, "invalid_password")
	}
	security, inRange := levelOf(securityV)
	if !inRange {
		return 0, nil, fail(http.StatusBadRequest, "invalid_security")
	}
	who := logsafe.Clean(admin.String())
	slog.Info("admin: bnetaccount create *** ", "admin", who, "email", logsafe.Clean(email), "security", security)
	result, err := a.SOAP(r.Context(), "bnetaccount create "+email+" "+password)
	if err != nil {
		slog.Warn("admin: account not created", "admin", who, "email", logsafe.Clean(email),
			"error", logsafe.Clean(soapText(err)))
		return 0, nil, fail(http.StatusBadRequest, soapText(err))
	}
	if !strings.Contains(strings.ToLower(result), "created") {
		slog.Warn("admin: account: unexpected answer", "admin", who, "email", logsafe.Clean(email),
			"answer", logsafe.Clean(pyjson.Repr(result)))
		if result == "" {
			result = "unexpected answer"
		}
		return 0, nil, fail(http.StatusBadRequest, result)
	}
	m := gameAccountRE.FindStringSubmatch(result)
	if m == nil {
		return 0, nil, fail(http.StatusBadRequest, "no game account created")
	}
	account := m[1]
	if security > 0 {
		command := fmt.Sprintf("account set gmlevel %s %d -1", account, security)
		slog.Info("admin command", "admin", who, "command", logsafe.Clean(command))
		if _, err := a.SOAP(r.Context(), command); err != nil {
			slog.Warn("admin command failed", "admin", who, "command", logsafe.Clean(command),
				"error", logsafe.Clean(soapText(err)))
			return 0, nil, fail(http.StatusBadRequest, soapText(err), "account", account)
		}
	}
	return http.StatusOK, pyjson.Obj("ok", true, "account", account), nil
}

// levelOf is a security level of the body: an integer (not a bool) from 0 to AdminLevel.
func levelOf(v any) (int64, bool) {
	if !isInt(v) {
		return 0, false
	}
	n, _ := pyInt(v)
	return n, n >= 0 && n <= AdminLevel
}

// Console is POST /api/admin/console: a command run on the worldserver, its output or the server's refusal.
func (a *API) Console(r *http.Request) (int, any, error) {
	admin, err := a.Authenticate(r)
	if err != nil {
		return 0, nil, err
	}
	body, err := jsonBody(r)
	if err != nil {
		return 0, nil, err
	}
	command, ok := pyjson.Get(body, "command").(string)
	if !ok || py.Strip(command) == "" || py.Len(command) > 1000 {
		return 0, nil, fail(http.StatusBadRequest, "bad_request")
	}
	command = py.Strip(command)
	slog.Info("admin console", "admin", logsafe.Clean(admin.String()), "command", logsafe.Clean(Redact(command)))
	output, err := a.SOAP(r.Context(), command)
	if err != nil {
		return http.StatusOK, pyjson.Obj("ok", false, "output", soapText(err)), nil
	}
	return http.StatusOK, pyjson.Obj("ok", true, "output", output), nil
}

// secretCommands are the commands whose arguments carry a password: their words, and how many arguments to keep
// before hiding the rest.
var secretCommands = []struct {
	words string
	keep  int
}{
	{"bnetaccount create", 1},
	{"bnetaccount set password", 1},
	{"bnetaccount password", 0},
	{"account create", 1},
	{"account set password", 1},
	{"account password", 0},
}

// Redact is the command as it may be logged: password arguments replaced by ***. The server takes shortened command
// words ("bnetacc cre"), so a word counts when it begins the full one: better to hide too much.
func Redact(command string) string {
	words := py.Split(command)
	lowered := make([]string, len(words))
	for i, w := range words {
		lowered[i] = strings.TrimLeft(strings.ToLower(w), ".")
	}
	for _, c := range secretCommands {
		prefix := strings.Fields(c.words)
		n := len(prefix)
		if len(lowered) < n {
			continue
		}
		match := true
		for i, full := range prefix {
			if lowered[i] == "" || !strings.HasPrefix(full, lowered[i]) {
				match = false
				break
			}
		}
		if match {
			out := append([]string(nil), words[:min(n+c.keep, len(words))]...)
			for range words[min(n+c.keep, len(words)):] {
				out = append(out, "***")
			}
			return strings.Join(out, " ")
		}
	}
	return strings.Join(words, " ")
}
