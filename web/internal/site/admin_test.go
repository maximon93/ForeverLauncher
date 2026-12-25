// SPDX-FileCopyrightText: 2026 Blair Hamilton
// SPDX-License-Identifier: GPL-2.0-or-later

package site

import (
	"context"
	"database/sql/driver"
	"errors"
	"fmt"
	"net/http"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/ForeverCoreProject/ForeverLauncher/web/internal/adminapi"
	"github.com/ForeverCoreProject/ForeverLauncher/web/internal/fakesql"
)

// Ported from web/tests/test_admin.py.

// ---------------- auth ----------------

func TestBadOrExpiredTokenIs401(t *testing.T) {
	for _, headers := range []map[string]string{
		{},
		{"Authorization": "Bearer short"},
		{"Authorization": "Basic " + adminToken},
		{"Authorization": "Bearer " + strings.Repeat("G", 64)},
		auth(expiredToken),
		// a token with something after its 64 digits
		{"Authorization": "Bearer " + adminToken + "0"},
	} {
		w := newWorld(t)
		expect(t, w.get("/api/admin/me", headers), http.StatusUnauthorized, `{"error": "unauthorized"}`)
		if _, malformed := headers["Authorization"]; malformed &&
			headers["Authorization"] != auth(expiredToken)["Authorization"] {
			for _, q := range w.db.Queries() {
				t.Errorf("%q reached the database: %s", headers["Authorization"], q.Query)
			}
		}
	}
}

func TestNonAdminIs403(t *testing.T) {
	w := newWorld(t)
	expect(t, w.get("/api/admin/me", auth(playerToken)), http.StatusForbidden, `{"error": "forbidden"}`)
}

// A level 2 game account is not an administrator, and neither is a level 3 on one realm only: the query asks for the
// level on every realm (RealmID -1), and the fake answers that question only.
func TestOnlyALevel3OnEveryRealmIsAnAdmin(t *testing.T) {
	w := newWorld(t)
	w.games[1] = []gameRow{{id: 2, username: "1#1", security: 2}, {id: 3, username: "1#2", security: 1}}
	expect(t, w.get("/api/admin/me", auth(adminToken)), http.StatusForbidden, `{"error": "forbidden"}`)
	w.games[1] = []gameRow{{id: 2, username: "1#1", security: 1}, {id: 3, username: "1#2", security: 3}}
	expect(t, w.get("/api/admin/me", auth(adminToken)), http.StatusOK, "")
	w.games[1] = []gameRow{{id: 2, username: "1#1", security: 3}, {id: 3, username: "1#2", security: 0}}
	expect(t, w.get("/api/admin/me", auth(adminToken)), http.StatusOK, "")
	for _, q := range w.db.Queries() {
		if strings.Contains(q.Query, "MAX(aa.SecurityLevel)") && !strings.Contains(q.Query, "aa.RealmID = -1") {
			t.Errorf("the level is not the one on every realm: %s", q.Query)
		}
	}
}

func TestAdminMe(t *testing.T) {
	w := newWorld(t)
	expect(t, w.get("/api/admin/me", auth(adminToken)), http.StatusOK,
		`{"admin": true, "accounts": [{"id": 2, "name": "WoW1", "security": 3}]}`)
	// the token is what follows the first space, stripped as Python strips; the scheme in any case
	// (a header is read as latin-1, so \xa0 and \x85 are the whitespace U+00A0 and U+0085; U+3000 arrives as three bytes that are not)
	expect(
		t,
		w.get("/api/admin/me", map[string]string{"Authorization": "bEARER  \xa0\x85" + adminToken}),
		http.StatusOK,
		"",
	)
}

// The token's hash must match what the database stored: a row for another hash is not this token's.
func TestAStoredHashThatDiffersIsRefused(t *testing.T) {
	w := newWorld(t)
	w.answers = func(query string, _ []driver.Value) (fakesql.Answer, bool) {
		if strings.Contains(query, "battlenet_launcher_tokens") {
			return rows(3, []driver.Value{int64(1), "ADMIN@EXAMPLE.COM", hashed(playerToken)}), true
		}
		return fakesql.Answer{}, false
	}
	expect(t, w.get("/api/admin/me", auth(adminToken)), http.StatusUnauthorized, `{"error": "unauthorized"}`)
	// the stored hash is compared without regard to case, as bnetserver may store either
	w.answers = func(query string, _ []driver.Value) (fakesql.Answer, bool) {
		if strings.Contains(query, "battlenet_launcher_tokens") {
			return rows(3, []driver.Value{int64(1), "ADMIN@EXAMPLE.COM", strings.ToLower(hashed(adminToken))}), true
		}
		return fakesql.Answer{}, false
	}
	expect(t, w.get("/api/admin/me", auth(adminToken)), http.StatusOK, "")
}

// ---------------- the player's own account ----------------

func TestAnyPlayerReadsTheirOwnBattleTag(t *testing.T) {
	w := newWorld(t)
	expect(t, w.get("/api/account/me", auth(playerToken)), http.StatusOK, `{"battleTag": "Arthas#4821"}`)
}

func TestAnAccountWithoutABattleTagSaysSo(t *testing.T) {
	w := newWorld(t)
	expect(t, w.get("/api/account/me", auth(adminToken)), http.StatusOK, `{"battleTag": ""}`)
}

func TestAccountMeNeedsAValidLauncherToken(t *testing.T) {
	for _, headers := range []map[string]string{{}, {"Authorization": "Bearer short"}, auth(expiredToken)} {
		w := newWorld(t)
		expect(t, w.get("/api/account/me", headers), http.StatusUnauthorized, `{"error": "unauthorized"}`)
	}
}

func TestAccountMeFailuresCountTowardTheSameBlock(t *testing.T) {
	w := newWorld(t)
	for range 10 {
		w.get("/api/account/me", auth(expiredToken))
	}
	expect(t, w.get("/api/admin/me", auth(adminToken)), http.StatusTooManyRequests, `{"error": "rate_limited"}`)
}

func TestAccountMeDatabaseDownIs503(t *testing.T) {
	w := newWorld(t)
	w.answers = func(query string, _ []driver.Value) (fakesql.Answer, bool) {
		if strings.HasPrefix(query, "SELECT battle_tag") {
			return fakesql.Answer{Err: errors.New("down")}, true
		}
		return fakesql.Answer{}, false
	}
	expect(t, w.get("/api/account/me", auth(playerToken)), http.StatusServiceUnavailable,
		`{"error": "database_unavailable"}`)
}

func TestAccountWalletIsPrivateAndUsesTheSelectedGameAccount(t *testing.T) {
	w := newWorld(t)
	w.answers = func(query string, args []driver.Value) (fakesql.Answer, bool) {
		if !strings.Contains(query, "auth.account_shop_points") {
			return fakesql.Answer{}, false
		}
		if !strings.Contains(query, "a.battlenet_account = ? AND (? = '' OR a.username = ?)") {
			t.Errorf("wallet lookup is not scoped to the owner and selected game account: %s", query)
		}
		switch {
		case reflect.DeepEqual(args, []driver.Value{int64(7), "", ""}),
			reflect.DeepEqual(args, []driver.Value{int64(7), "7#1", "7#1"}):
			return rows(1, []driver.Value{int64(125)}), true
		case reflect.DeepEqual(args, []driver.Value{int64(7), "7#2", "7#2"}):
			return rows(1, []driver.Value{int64(0)}), true
		case reflect.DeepEqual(args, []driver.Value{int64(7), "1#1", "1#1"}):
			return rows(1), true
		default:
			t.Errorf("unexpected wallet arguments: %v", args)
			return rows(1), true
		}
	}
	const path = "/api/account/wallet"
	expect(t, w.get(path, nil), http.StatusUnauthorized, `{"error": "unauthorized"}`)
	expect(t, w.get(path, auth(expiredToken)), http.StatusUnauthorized, `{"error": "unauthorized"}`)
	expect(t, w.get(path, auth(playerToken)), http.StatusOK, `{"balance": 125}`)
	selected := w.get(path+"?gameAccount=7%231", auth(playerToken))
	expect(t, selected, http.StatusOK, `{"balance": 125}`)
	if cacheControl := selected.header.Get("Cache-Control"); cacheControl != "no-store" {
		t.Errorf("wallet Cache-Control = %q, want no-store", cacheControl)
	}
	expect(t, w.get(path+"?gameAccount=7%232", auth(playerToken)), http.StatusOK, `{"balance": 0}`)
	expect(t, w.get(path+"?gameAccount=1%231", auth(playerToken)), http.StatusNotFound, `{"error": "game_account_not_found"}`)
}

func TestTokenHashIsUppercaseSHA256OfTokenText(t *testing.T) {
	w := newWorld(t)
	w.get("/api/admin/me", auth(strings.Repeat("ab", 32)))
	var seen []driver.Value
	for _, q := range w.db.Queries() {
		if strings.Contains(q.Query, "battlenet_launcher_tokens") {
			seen = append(seen, q.Args...)
		}
	}
	if want := []driver.Value{hashed(strings.Repeat("ab", 32))}; !reflect.DeepEqual(seen, want) {
		t.Errorf("looked up %v, want %v", seen, want)
	}
}

func TestTokenNeverLogged(t *testing.T) {
	w := newWorld(t)
	w.get("/api/admin/me", auth(expiredToken))
	w.get("/api/admin/me", auth(playerToken))
	w.get("/api/admin/me", auth(adminToken))
	logs := w.logText()
	if logs == "" {
		t.Fatal("the refusals should have been logged")
	}
	for _, token := range []string{expiredToken, playerToken, adminToken} {
		if strings.Contains(logs, token) {
			t.Errorf("token %s… logged", token[:4])
		}
	}
}

func TestAuthFailuresRateLimitedPerIP(t *testing.T) {
	w := newWorld(t)
	w.s.cfg.AuthFailuresPerHour = 3
	for range 3 {
		expect(t, w.get("/api/admin/me", auth(expiredToken)), http.StatusUnauthorized, "")
	}
	// even a good token, once blocked
	expect(t, w.get("/api/admin/me", auth(adminToken)), http.StatusTooManyRequests, `{"error": "rate_limited"}`)
	other := auth(adminToken)
	other["X-Forwarded-For"] = "203.0.113.9"
	expect(t, w.get("/api/admin/me", other), http.StatusOK, "")
}

// A 403 counts toward the block too, and the window is an hour.
func TestRefusalsAreForgottenAfterAnHour(t *testing.T) {
	w := newWorld(t)
	w.s.cfg.AuthFailuresPerHour = 2
	now := w.s.Admin.Now()
	w.s.Admin.Now = func() time.Time { return now }
	w.get("/api/admin/me", auth(playerToken))
	w.get("/api/admin/me", auth(playerToken))
	expect(t, w.get("/api/admin/me", auth(adminToken)), http.StatusTooManyRequests, "")
	w.s.Admin.Now = func() time.Time { return now.Add(time.Hour + time.Second) }
	expect(t, w.get("/api/admin/me", auth(adminToken)), http.StatusOK, "")
}

func TestDatabaseDownIs503(t *testing.T) {
	w := newWorld(t)
	w.dbDown = errors.New("down")
	expect(t, w.get("/api/admin/me", auth(adminToken)), http.StatusServiceUnavailable, "")
}

// ---------------- server actions ----------------

func TestServerComposeIs501(t *testing.T) {
	w := newWorld(t)
	expect(t, w.call(http.MethodPost, "/api/admin/server", map[string]any{"action": "restart", "component": "all"},
		auth(adminToken)), http.StatusNotImplemented, `{"error": "not_supported"}`)
}

func TestServerNeedsAuthBeforeAnything(t *testing.T) {
	w := newWorld(t)
	expect(t, w.call(http.MethodPost, "/api/admin/server", map[string]any{"action": "stop", "component": "all"},
		auth(playerToken)), http.StatusForbidden, "")
}

func TestServerBadRequest(t *testing.T) {
	for _, body := range []any{
		map[string]any{"action": "reboot", "component": "all"},
		map[string]any{"action": "stop", "component": "mysql"},
		map[string]any{"action": "stop", "component": "all", "force": "yes"},
		[]any{},
	} {
		w := newWorld(t)
		expect(t, w.call(http.MethodPost, "/api/admin/server", body, auth(adminToken)), http.StatusBadRequest, "")
	}
}

// fakeK8s is the Kubernetes API of the kustomize manifests: a Deployment per component, pods labeled app=<name>.
type fakeK8s struct {
	fakeAPI
	replicas, ready int
}

func newK8s(t *testing.T, w *world) *fakeK8s {
	t.Helper()
	f := &fakeK8s{replicas: 1, ready: 1}
	f.answer = func(method, path string, query map[string]string, _ any) *http.Response {
		if method == http.MethodGet && strings.HasSuffix(path, "/pods") {
			app := strings.SplitN(query["labelSelector"], "=", 2)[1]
			return jsonResp(200, obj(fmt.Sprintf(`{"items": [{"metadata": {}, "status": {"containerStatuses": [
				{"name": %q, "restartCount": 2, "state": {"running": {"startedAt": "2026-12-12T10:00:00Z"}}},
				{"name": "bot-bridge", "restartCount": 5, "state": {}}]}}]}`, app)))
		}
		if method == http.MethodGet {
			name := path[strings.LastIndex(path, "/")+1:]
			return jsonResp(200, obj(fmt.Sprintf(`{"spec": {"replicas": %d, "template": {"spec": {"containers": [
				{"name": %q, "image": "forever-trinitycore:%s"}, {"name": "bot-bridge", "image": "x"}]}}},
				"status": {"readyReplicas": %d, "updatedReplicas": %d}}`, f.replicas, name, name, f.ready, f.ready)))
		}
		return jsonResp(200, obj(`{}`))
	}
	t.Setenv("KUBERNETES_SERVICE_HOST", "10.96.0.1")
	w.s.Admin.KubeHTTP = f.client()
	return f
}

func post(w *world, path string, body any) answer {
	return w.call(http.MethodPost, path, body, auth(adminToken))
}

func checkPatches(t *testing.T, got [][2]any, want ...[2]any) {
	t.Helper()
	if len(got) == 0 && len(want) == 0 {
		return
	}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("patches %v\nwant %v", got, want)
	}
}

func TestPlayersOnlineBlocksWorldserverActions(t *testing.T) {
	w := newWorld(t)
	k := newK8s(t, w)
	w.players, w.bots = []string{"Arthas", "Jaina"}, 40
	for _, component := range []string{"worldserver", "all"} {
		expect(t, post(w, "/api/admin/server", map[string]any{"action": "stop", "component": component}),
			http.StatusConflict, `{"error": "players_online", "players": ["Arthas", "Jaina"]}`)
	}
	checkPatches(t, k.patches())
}

func TestPlayersOnlineDoesNotBlockBnetserver(t *testing.T) {
	w := newWorld(t)
	k := newK8s(t, w)
	w.players = []string{"Arthas"}
	expect(t, post(w, "/api/admin/server", map[string]any{"action": "stop", "component": "bnetserver"}),
		http.StatusAccepted, `{"ok": true}`)
	checkPatches(t, k.patches(),
		[2]any{"/apis/apps/v1/namespaces/forever/deployments/bnetserver/scale", obj(`{"spec": {"replicas": 0}}`)})
}

func TestForceOverridesPlayersOnline(t *testing.T) {
	w := newWorld(t)
	k := newK8s(t, w)
	w.players = []string{"Arthas"}
	expect(t, post(w, "/api/admin/server", map[string]any{"action": "start", "component": "all", "force": true}),
		http.StatusAccepted, `{"ok": true}`)
	checkPatches(t, k.patches(),
		[2]any{"/apis/apps/v1/namespaces/forever/deployments/worldserver/scale", obj(`{"spec": {"replicas": 1}}`)},
		[2]any{"/apis/apps/v1/namespaces/forever/deployments/bnetserver/scale", obj(`{"spec": {"replicas": 1}}`)})
	for _, c := range k.all() {
		if c.method == http.MethodPatch && c.contentType != "application/merge-patch+json" {
			t.Errorf("PATCH %s as %s", c.path, c.contentType)
		}
	}
}

func restartedAt(t *testing.T, body any) string {
	t.Helper()
	v := body
	for _, k := range []string{"spec", "template", "metadata", "annotations", "kubectl.kubernetes.io/restartedAt"} {
		m, _ := v.(map[string]any)
		v = m[k]
	}
	s, _ := v.(string)
	return s
}

func TestRestartPatchesRestartedAt(t *testing.T) {
	w := newWorld(t)
	k := newK8s(t, w)
	expect(t, post(w, "/api/admin/server", map[string]any{"action": "restart", "component": "worldserver"}),
		http.StatusAccepted, "")
	p := k.patches()
	if len(p) != 1 || p[0][0] != "/apis/apps/v1/namespaces/forever/deployments/worldserver" {
		t.Fatalf("patches %v", p)
	}
	if stamp := restartedAt(t, p[0][1]); !strings.HasSuffix(stamp, "Z") || !strings.Contains(stamp, "T") {
		t.Errorf("stamp %q", stamp)
	}
}

func TestRealmInItsOwnNamespaceUnderAnotherName(t *testing.T) {
	w := newWorld(t)
	k := newK8s(t, w)
	t.Setenv("REALM_NAMESPACE", "realm-forever")
	w.s.cfg.WorldWorkload = "world-normal"
	expect(t, post(w, "/api/admin/server", map[string]any{"action": "stop", "component": "all", "force": true}),
		http.StatusAccepted, "")
	checkPatches(t, k.patches(),
		[2]any{"/apis/apps/v1/namespaces/realm-forever/deployments/world-normal/scale", obj(`{"spec": {"replicas": 0}}`)},
		[2]any{"/apis/apps/v1/namespaces/forever/deployments/bnetserver/scale", obj(`{"spec": {"replicas": 0}}`)})
}

func TestBotsInTheirOwnNamespace(t *testing.T) {
	w := newWorld(t)
	k := newK8s(t, w)
	t.Setenv("BOTS_NAMESPACE", "bots")
	expect(t, post(w, "/api/admin/bots/ollama", map[string]any{"on": false}), http.StatusAccepted, "")
	calls := k.all()
	paths := make([]string, 0, len(calls))
	for _, c := range calls {
		paths = append(paths, c.method+" "+c.path)
	}
	want := []string{
		"GET /apis/apps/v1/namespaces/bots/deployments/bot-chat",
		"PATCH /apis/apps/v1/namespaces/bots/deployments/bot-chat/scale",
		// forever-env is the realm's, in the website's namespace
		"GET /api/v1/namespaces/forever/configmaps/forever-env",
	}
	if !reflect.DeepEqual(paths, want) {
		t.Errorf("calls %v\nwant %v", paths, want)
	}
}

func TestK8sFailureIs502(t *testing.T) {
	w := newWorld(t)
	k := newK8s(t, w)
	k.answer = func(string, string, map[string]string, any) *http.Response { return jsonResp(403, obj(`{}`)) }
	expect(t, post(w, "/api/admin/server", map[string]any{"action": "restart", "component": "bnetserver"}),
		http.StatusBadGateway, `{"error": "orchestrator_error"}`)
}

// ---------------- status ----------------

func TestStatusKubernetes(t *testing.T) {
	w := newWorld(t)
	k := newK8s(t, w)
	w.players, w.bots = []string{"Arthas"}, 40
	a := w.get("/api/admin/status", auth(adminToken))
	expect(t, a, http.StatusOK, "")
	if field(t, a, "orchestrator") != "kubernetes" || field(t, a, "players_online") != 1.0 ||
		!reflect.DeepEqual(field(t, a, "players"), []any{"Arthas"}) || field(t, a, "bots_online") != 40.0 {
		t.Errorf("status %s", a.body)
	}
	if !reflect.DeepEqual(field(t, a, "realm"), obj(`{"name": "Forever", "online": true}`)) {
		t.Errorf("realm %v", field(t, a, "realm"))
	}
	if !reflect.DeepEqual(field(t, a, "components", 0), obj(`{"name": "worldserver", "state": "running",
		"ready": true, "replicas": 1, "image": "forever-trinitycore:worldserver", "restarts": 2,
		"since": "2026-12-12T10:00:00Z"}`)) {
		t.Errorf("worldserver %v", field(t, a, "components", 0))
	}
	if field(t, a, "components", 1, "name") != "bnetserver" {
		t.Errorf("components %v", field(t, a, "components"))
	}
	found := false
	for _, c := range k.all() {
		found = found || c.method == http.MethodGet && c.path == "/api/v1/namespaces/forever/pods" &&
			reflect.DeepEqual(c.query, map[string]string{"labelSelector": "app=worldserver"})
	}
	if !found {
		t.Error("the worldserver's pods were not asked for by app=worldserver")
	}
}

func TestStatusStates(t *testing.T) {
	for _, c := range []struct {
		state           string
		replicas, ready int
	}{{"stopped", 0, 0}, {"starting", 1, 0}, {"running", 1, 1}} {
		w := newWorld(t)
		k := newK8s(t, w)
		k.replicas, k.ready = c.replicas, c.ready
		a := w.get("/api/admin/status", auth(adminToken))
		if field(t, a, "components", 0, "state") != c.state ||
			field(t, a, "components", 0, "ready") != (c.state == "running") {
			t.Errorf("%d/%d: %v", c.replicas, c.ready, field(t, a, "components", 0))
		}
	}
}

func TestStatusK8sUnreachableIsUnknown(t *testing.T) {
	w := newWorld(t)
	k := newK8s(t, w)
	k.answer = func(string, string, map[string]string, any) *http.Response { return jsonResp(500, obj(`{}`)) }
	a := w.get("/api/admin/status", auth(adminToken))
	if field(t, a, "components", 0, "state") != "unknown" || field(t, a, "components", 1, "state") != "unknown" {
		t.Errorf("components %v", field(t, a, "components"))
	}
}

func TestStatusCompose(t *testing.T) {
	w := newWorld(t)
	w.s.Admin.PortOpen = func(_ context.Context, host string, _ int) bool { return host == "worldserver" }
	a := w.get("/api/admin/status", auth(adminToken))
	if field(t, a, "orchestrator") != "none" || field(t, a, "components", 0, "state") != "running" ||
		field(t, a, "components", 1, "state") != "unknown" || field(t, a, "components", 1, "name") != "bnetserver" {
		t.Errorf("status %s", a.body)
	}
}

// Without the playerbot module's table, the bots are told apart by their e-mail alone.
func TestPlayersWithoutThePlayerbotTable(t *testing.T) {
	w := newWorld(t)
	w.players, w.bots = []string{"Arthas"}, 3
	w.answers = func(query string, _ []driver.Value) (fakesql.Answer, bool) {
		if strings.Contains(query, "playerbot_v2_account") {
			return fakesql.Answer{Err: errNoSuchTable}, true
		}
		return fakesql.Answer{}, false
	}
	a := w.get("/api/admin/status", auth(adminToken))
	if field(t, a, "players_online") != 1.0 || field(t, a, "bots_online") != 3.0 {
		t.Errorf("status %s", a.body)
	}
	// any other database error: no players, no bots, and still an answer
	w.answers = func(query string, _ []driver.Value) (fakesql.Answer, bool) {
		if strings.Contains(query, "playerbot_v2_account") {
			return fakesql.Answer{Err: errors.New("gone")}, true
		}
		return fakesql.Answer{}, false
	}
	a = w.get("/api/admin/status", auth(adminToken))
	if field(t, a, "players_online") != 0.0 || field(t, a, "bots_online") != 0.0 {
		t.Errorf("status %s", a.body)
	}
}

// ---------------- accounts ----------------

func TestCreateAccountWithGMLevel(t *testing.T) {
	w := newWorld(t)
	w.soap.answers["bnetaccount create"] = "Battle.net account created: NEW@EXAMPLE.COM with game account 42#1"
	expect(t, post(w, "/api/admin/accounts", map[string]any{
		"email": "new@example.com", "password": "Secret-pass1", "security": 2,
	}), http.StatusOK, `{"ok": true, "account": "42#1"}`)
	if want := []string{
		"bnetaccount create new@example.com Secret-pass1",
		"account set gmlevel 42#1 2 -1",
	}; !reflect.DeepEqual(
		w.soap.commands(),
		want,
	) {
		t.Errorf("sent %q", w.soap.commands())
	}
	logs := w.logText()
	if strings.Contains(logs, "Secret-pass1") || !strings.Contains(logs, "ADMIN@EXAMPLE.COM") {
		t.Errorf("logs:\n%s", logs)
	}
}

func TestCreateAccountSecurityZeroSkipsGMLevel(t *testing.T) {
	w := newWorld(t)
	w.soap.answers["bnetaccount create"] = "Battle.net account created: A@B.CO with game account 5#1"
	expect(t, post(w, "/api/admin/accounts", map[string]any{"email": "a@b.co", "password": "Secret-pass1"}),
		http.StatusOK, `{"ok": true, "account": "5#1"}`)
	if len(w.soap.commands()) != 1 {
		t.Errorf("sent %q", w.soap.commands())
	}
}

func TestCreateAccountValidation(t *testing.T) {
	for _, c := range []struct {
		body any
		code string
	}{
		{map[string]any{"email": "nope", "password": "Secret-pass1"}, "invalid_email"},
		{map[string]any{"email": "a@b.co", "password": "short"}, "invalid_password"},
		{map[string]any{"email": "a@b.co", "password": "has space 123"}, "invalid_password"},
		{map[string]any{"email": "a@b.co", "password": "Secret-pass1", "security": 4}, "invalid_security"},
		{map[string]any{"email": "a@b.co", "password": "Secret-pass1", "security": true}, "invalid_security"},
		// and the cases the Python tests did not list: a float, null, a newline after the password
		{`{"email": "a@b.co", "password": "Secret-pass1", "security": 1.0}`, "invalid_security"},
		{map[string]any{"email": "a@b.co", "password": "Secret-pass1", "security": nil}, "invalid_security"},
		{map[string]any{"email": "a@b.co", "password": "Secret-pass1\n"}, "invalid_password"},
		{map[string]any{"email": 7, "password": "Secret-pass1"}, "invalid_email"},
	} {
		w := newWorld(t)
		expect(t, post(w, "/api/admin/accounts", c.body), http.StatusBadRequest, `{"error": "`+c.code+`"}`)
		if len(w.soap.commands()) != 0 {
			t.Errorf("%v: sent %q", c.body, w.soap.commands())
		}
	}
}

func TestCreateAccountSOAPErrorIs400(t *testing.T) {
	w := newWorld(t)
	w.soap.answers["bnetaccount create"] = soapError("Account with this name already exist!")
	expect(t, post(w, "/api/admin/accounts", map[string]any{"email": "a@b.co", "password": "Secret-pass1"}),
		http.StatusBadRequest, `{"error": "Account with this name already exist!"}`)
}

func TestCreateAccountOddAnswers(t *testing.T) {
	w := newWorld(t)
	w.soap.answers["bnetaccount create"] = ""
	expect(t, post(w, "/api/admin/accounts", map[string]any{"email": "a@b.co", "password": "Secret-pass1"}),
		http.StatusBadRequest, `{"error": "unexpected answer"}`)
	w.soap.answers["bnetaccount create"] = "Account created, somehow"
	expect(t, post(w, "/api/admin/accounts", map[string]any{"email": "a@b.co", "password": "Secret-pass1"}),
		http.StatusBadRequest, `{"error": "no game account created"}`)
	w.soap.answers["bnetaccount create"] = "Battle.net account created: A@B.CO with game account 5#1"
	w.soap.answers["account set gmlevel"] = soapError("Your security level is too low")
	expect(t, post(w, "/api/admin/accounts", map[string]any{"email": "a@b.co", "password": "Secret-pass1", "security": 3}),
		http.StatusBadRequest, `{"error": "Your security level is too low", "account": "5#1"}`)
}

// ---------------- console ----------------

func TestConsoleRunsCommand(t *testing.T) {
	w := newWorld(t)
	w.soap.answers["server info"] = "Uptime: 1h"
	expect(t, post(w, "/api/admin/console", map[string]any{"command": "server info"}), http.StatusOK,
		`{"ok": true, "output": "Uptime: 1h"}`)
}

func TestConsoleSOAPError(t *testing.T) {
	w := newWorld(t)
	w.soap.answers["nonsense"] = soapError("There is no such command")
	expect(t, post(w, "/api/admin/console", map[string]any{"command": "nonsense"}), http.StatusOK,
		`{"ok": false, "output": "There is no such command"}`)
}

func TestConsoleBadRequest(t *testing.T) {
	for _, body := range []any{
		map[string]any{},
		map[string]any{"command": "  "},
		map[string]any{"command": 7},
		map[string]any{"command": strings.Repeat("x", 1001)},
	} {
		w := newWorld(t)
		expect(t, post(w, "/api/admin/console", body), http.StatusBadRequest, `{"error": "bad_request"}`)
	}
	w := newWorld(t)
	for _, body := range []string{"", "nope", "[1]", `{"command": "x"} x`, "\xff"} {
		expect(t, post(w, "/api/admin/console", body), http.StatusBadRequest, `{"error": "invalid_json"}`)
	}
}

func TestConsoleLogsRedacted(t *testing.T) {
	w := newWorld(t)
	post(w, "/api/admin/console", map[string]any{"command": "account set password 5#1 Hunter22 Hunter22"})
	logs := w.logText()
	if strings.Contains(logs, "Hunter22") || !strings.Contains(logs, "account set password 5#1 *** ***") {
		t.Errorf("logs:\n%s", logs)
	}
	if want := []string{"account set password 5#1 Hunter22 Hunter22"}; !reflect.DeepEqual(w.soap.commands(), want) {
		t.Errorf("sent %q", w.soap.commands())
	}
}

func TestRedact(t *testing.T) {
	for command, logged := range map[string]string{
		"bnetaccount create a@b.co Pw123456":      "bnetaccount create a@b.co ***",
		".BNETACCOUNT  Create a@b.co Pw123456":    ".BNETACCOUNT Create a@b.co ***",
		"bnetaccount set password a@b.co Pw1 Pw1": "bnetaccount set password a@b.co *** ***",
		"account create bob Pw123456":             "account create bob ***",
		"account set password bob Pw1 Pw1":        "account set password bob *** ***",
		"account password old new new":            "account password *** *** ***",
		"account set gmlevel 5#1 3 -1":            "account set gmlevel 5#1 3 -1",
		"server info":                             "server info",
		"bnetacc cre a@b.co Pw123456":             "bnetacc cre a@b.co ***",
		"account create":                          "account create",
		"acc set pass":                            "acc set pass",
	} {
		if got := adminapi.Redact(command); got != logged {
			t.Errorf("%q: %q, want %q", command, got, logged)
		}
	}
}

// ---------------- kind-compose: StatefulSets ----------------

// newStatefulSets is the Kubernetes API of a realm that kind-compose deployed: no Deployments, one StatefulSet per
// service, pods labeled kind-compose/service=<name>.
func newStatefulSets(t *testing.T, w *world, strategy *string) *fakeAPI {
	t.Helper()
	f := &fakeAPI{}
	f.answer = func(method, path string, query map[string]string, _ any) *http.Response {
		if strings.Contains(path, "/deployments/") {
			return jsonResp(404, obj(`{}`))
		}
		if method == http.MethodGet && strings.HasSuffix(path, "/pods") {
			name := strings.SplitN(query["labelSelector"], "kind-compose/service=", 2)[1]
			return jsonResp(200, obj(fmt.Sprintf(`{"items": [{"metadata": {"name": "%s-1"}, "status": {
				"containerStatuses": [{"name": %q, "restartCount": 1,
				"state": {"running": {"startedAt": "2026-12-14T20:00:00Z"}}}]}}]}`, name, name)))
		}
		if method == http.MethodGet && strings.Contains(path, "/statefulsets/") {
			name := path[strings.LastIndex(path, "/")+1:]
			return jsonResp(200, obj(fmt.Sprintf(`{"spec": {"replicas": 1, "updateStrategy": {"type": %q},
				"selector": {"matchLabels": {"kind-compose/project": "forever", "kind-compose/service": %q}},
				"template": {"spec": {"containers": [{"name": %q, "image": "img:%s"}]}}},
				"status": {"readyReplicas": 1, "updatedReplicas": 0}}`, *strategy, name, name, name)))
		}
		return jsonResp(200, obj(`{}`))
	}
	t.Setenv("KUBERNETES_SERVICE_HOST", "10.96.0.1")
	w.s.Admin.KubeHTTP = f.client()
	return f
}

func TestStatusReadsStatefulSetsWhenThereIsNoDeployment(t *testing.T) {
	w := newWorld(t)
	strategy := "OnDelete"
	f := newStatefulSets(t, w, &strategy)
	a := w.get("/api/admin/status", auth(adminToken))
	if !reflect.DeepEqual(field(t, a, "components", 0), obj(`{"name": "worldserver", "state": "running", "ready": true,
		"replicas": 1, "image": "img:worldserver", "restarts": 1, "since": "2026-12-14T20:00:00Z"}`)) {
		t.Errorf("worldserver %v", field(t, a, "components", 0))
	}
	if field(t, a, "components", 1, "state") != "running" {
		t.Errorf("bnetserver %v", field(t, a, "components", 1))
	}
	found := false
	for _, c := range f.all() {
		found = found || c.path == "/api/v1/namespaces/forever/pods" &&
			c.query["labelSelector"] == "kind-compose/project=forever,kind-compose/service=worldserver"
	}
	if !found {
		t.Error("the pods were not found with the StatefulSet's own selector")
	}
}

func TestStopScalesTheStatefulSet(t *testing.T) {
	w := newWorld(t)
	strategy := "OnDelete"
	f := newStatefulSets(t, w, &strategy)
	expect(t, post(w, "/api/admin/server", map[string]any{"action": "stop", "component": "bnetserver"}),
		http.StatusAccepted, "")
	checkPatches(t, f.patches(),
		[2]any{"/apis/apps/v1/namespaces/forever/statefulsets/bnetserver/scale", obj(`{"spec": {"replicas": 0}}`)})
}

func TestRestartOfAnOnDeleteStatefulSetDeletesItsPods(t *testing.T) {
	w := newWorld(t)
	strategy := "OnDelete"
	f := newStatefulSets(t, w, &strategy)
	expect(t, post(w, "/api/admin/server", map[string]any{"action": "restart", "component": "worldserver"}),
		http.StatusAccepted, "")
	var deleted []string
	for _, c := range f.all() {
		if c.method == http.MethodDelete {
			deleted = append(deleted, c.path)
		}
	}
	if !reflect.DeepEqual(deleted, []string{"/api/v1/namespaces/forever/pods/worldserver-1"}) {
		t.Errorf("deleted %v", deleted)
	}
	if len(f.patches()) != 0 {
		t.Error("a template annotation would not restart OnDelete pods")
	}
}

func TestRestartOfARollingStatefulSetPatchesRestartedAt(t *testing.T) {
	w := newWorld(t)
	strategy := "RollingUpdate"
	f := newStatefulSets(t, w, &strategy)
	expect(t, post(w, "/api/admin/server", map[string]any{"action": "restart", "component": "worldserver"}),
		http.StatusAccepted, "")
	p := f.patches()
	if len(p) != 1 || p[0][0] != "/apis/apps/v1/namespaces/forever/statefulsets/worldserver" ||
		restartedAt(t, p[0][1]) == "" {
		t.Errorf("patches %v", p)
	}
	for _, c := range f.all() {
		if c.method == http.MethodDelete {
			t.Errorf("deleted %s", c.path)
		}
	}
}
