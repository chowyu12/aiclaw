package server

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"time"

	"github.com/chowyu12/aiclaw/internal/model"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/agent"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/mail"
)

// One encrypted SQLite value keeps the selected account and its credentials
// atomic. Only the redacted copy is sent back to the settings page.
type mobileMailSettings struct {
	Accounts []mail.Account `json:"accounts"`
	Selected string         `json:"selected"`
}

const mobileMailKey = "mobile-mail"

func (s *Server) loadMobileMail(ctx context.Context) (mobileMailSettings, error) {
	var state mobileMailSettings
	rows, err := s.appDB.ListPluginConfig(ctx, mobileMailKey, "")
	if err == nil && len(rows) > 0 {
		err = json.Unmarshal([]byte(rows[0].Value), &state)
	}
	return state, err
}

func (s *Server) mobileMailbox() agent.Mailbox {
	state, err := s.loadMobileMail(context.Background())
	address := state.Selected
	return func(ctx context.Context) (mail.Account, error) {
		if err != nil {
			return mail.Account{}, err
		}
		current, err := s.loadMobileMail(ctx)
		if err != nil {
			return mail.Account{}, err
		}
		for _, a := range current.Accounts {
			if address == current.Selected && a.Address == address {
				return a, nil
			}
		}
		return mail.Account{}, errors.New("请先选择用于对话的邮箱")
	}
}

func (s *Server) mobileMail(ctx context.Context, f frame) (any, error) {
	var input mail.Account
	if len(f.Params) > 0 {
		if err := json.Unmarshal(f.Params, &input); err != nil {
			return nil, err
		}
	}
	s.mobileConfigMu.Lock()
	state, err := s.loadMobileMail(ctx)
	if err != nil {
		s.mobileConfigMu.Unlock()
		return nil, err
	}
	input.Address = strings.TrimSpace(input.Address)
	index := -1
	for i, a := range state.Accounts {
		if a.Address == input.Address {
			index = i
			break
		}
	}
	if f.Method == "mobile/mail/test" {
		s.mobileConfigMu.Unlock()
		if index < 0 {
			return nil, errors.New("邮箱不存在")
		}
		ctx, cancel := context.WithTimeout(ctx, 60*time.Second)
		defer cancel()
		return mail.TestConnections(ctx, state.Accounts[index]), nil
	}
	defer s.mobileConfigMu.Unlock()
	switch f.Method {
	case "mobile/mail/save":
		if index >= 0 && input.Password == "" {
			input.Password = state.Accounts[index].Password
		}
		input, err = input.Normalize()
		if err != nil {
			return nil, err
		}
		if !input.Ready() {
			return nil, errors.New("请输入邮箱授权码")
		}
		if index < 0 {
			state.Accounts = append(state.Accounts, input)
		} else {
			state.Accounts[index] = input
		}
		if state.Selected == "" {
			state.Selected = input.Address
		}
	case "mobile/mail/select", "mobile/mail/delete":
		if index < 0 {
			return nil, errors.New("邮箱不存在")
		}
		if f.Method == "mobile/mail/select" {
			state.Selected = input.Address
		} else {
			state.Accounts = append(state.Accounts[:index], state.Accounts[index+1:]...)
			if state.Selected == input.Address {
				state.Selected = ""
			}
		}
	}
	if f.Method != "mobile/mail/list" {
		encoded, err := json.Marshal(state)
		if err != nil {
			return nil, err
		}
		if err = s.appDB.SetPluginConfig(ctx, &model.PluginConfig{PluginUUID: mobileMailKey, Key: "accounts", Secret: true, Value: string(encoded)}); err != nil {
			return nil, err
		}
	}
	for i := range state.Accounts {
		state.Accounts[i].Password = ""
	}
	return state, nil
}
