// SPDX-FileCopyrightText: 2026 Blair Hamilton
// SPDX-License-Identifier: GPL-2.0-or-later

package site

import (
	"errors"
	"net/http"

	"github.com/ForeverCoreProject/ForeverLauncher/web/internal/adminapi"
)

// The launcher's admin API (/api/admin/..., docs/ADMIN_API.md) and /api/account/me, in the order the Python website
// included its routers after its own routes: admin, account, accounts, settings, bots.
func (s *Site) adminRoutes() []route {
	a := func(method, path string, h func(*http.Request) (int, any, error)) route {
		return route{re: compile(path), method: method, handle: func(w http.ResponseWriter, r *http.Request, _ []string) {
			s.answer(w, r, h)
		}}
	}
	api := func() *adminapi.API { return s.Admin }
	return []route{
		a(http.MethodGet, "/api/admin/me", func(r *http.Request) (int, any, error) { return api().Me(r) }),
		a(http.MethodGet, "/api/admin/status", func(r *http.Request) (int, any, error) { return api().Status(r) }),
		a(http.MethodPost, "/api/admin/server", func(r *http.Request) (int, any, error) { return api().Server(r) }),
		a(http.MethodPost, "/api/admin/accounts", func(r *http.Request) (int, any, error) { return api().CreateAccount(r) }),
		a(http.MethodPost, "/api/admin/console", func(r *http.Request) (int, any, error) { return api().Console(r) }),
		a(http.MethodGet, "/api/account/me", func(r *http.Request) (int, any, error) { return api().AccountMe(r) }),
		{re: compile("/api/account/wallet"), method: http.MethodGet, handle: func(w http.ResponseWriter, r *http.Request, _ []string) {
			w.Header().Set("Cache-Control", "no-store")
			s.answer(w, r, api().AccountWallet)
		}},
		a(http.MethodGet, "/api/admin/accounts", func(r *http.Request) (int, any, error) {
			return api().Search(r, query(r)["q"])
		}),
		{
			re: compile("/api/admin/accounts/{account_id}/level"), method: http.MethodPut,
			handle: func(w http.ResponseWriter, r *http.Request, p []string) {
				ids, ok := pathInts(w, []string{"account_id"}, p)
				if !ok {
					return
				}
				s.answer(w, r, func(r *http.Request) (int, any, error) { return api().SetLevel(r, ids[0]) })
			},
		},
		a(http.MethodGet, "/api/admin/settings", func(r *http.Request) (int, any, error) { return api().GetSettings(r) }),
		a(http.MethodPut, "/api/admin/settings", func(r *http.Request) (int, any, error) { return api().PutSettings(r) }),
		a(http.MethodGet, "/api/admin/bots/model", func(r *http.Request) (int, any, error) { return api().GetModel(r) }),
		a(http.MethodPost, "/api/admin/bots/model/pull", func(r *http.Request) (int, any, error) { return api().Pull(r) }),
		{
			re: compile("/api/admin/bots/model/{name:path}"), method: http.MethodDelete,
			handle: func(w http.ResponseWriter, r *http.Request, p []string) {
				s.answer(w, r, func(r *http.Request) (int, any, error) { return api().DeleteModel(r, p[0]) })
			},
		},
		a(http.MethodPost, "/api/admin/bots/ollama", func(r *http.Request) (int, any, error) { return api().ScaleOllama(r) }),
		a(http.MethodPost, "/api/admin/bots/model/select", func(r *http.Request) (int, any, error) {
			return api().SelectModel(r)
		}),
	}
}

// answer writes what an admin handler returned: its JSON, the ApiError's status and body, or a server error for
// anything the Python website did not catch.
func (s *Site) answer(w http.ResponseWriter, r *http.Request, h func(*http.Request) (int, any, error)) {
	status, v, err := h(r)
	var apiErr *adminapi.Error
	switch {
	case errors.As(err, &apiErr):
		jsonResponse(w, apiErr.Status, apiErr.Body)
	case err != nil:
		s.fail(w, r.URL.Path, err)
	default:
		jsonResponse(w, status, v)
	}
}
