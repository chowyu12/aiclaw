package mobile

import (
	"io"
	"net/http"
	"strings"
	"testing"
)

type releaseTransport func(*http.Request) (*http.Response, error)

func (fn releaseTransport) RoundTrip(req *http.Request) (*http.Response, error) { return fn(req) }

func TestOfficialUpdateSourceAndFallback(t *testing.T) {
	previous := releaseClient
	t.Cleanup(func() { releaseClient = previous })
	healthy := true
	githubTag := "v4.0.1"
	releaseClient = &http.Client{CheckRedirect: previous.CheckRedirect, Transport: releaseTransport(func(req *http.Request) (*http.Response, error) {
		response := &http.Response{StatusCode: 200, Header: make(http.Header), Body: io.NopCloser(strings.NewReader("")), ContentLength: 128}
		switch req.URL.Host {
		case "zhouyimo.cn":
			if !healthy {
				response.StatusCode = 404
			} else if req.Method == http.MethodGet {
				response.Body = io.NopCloser(strings.NewReader(`{"tag_name":"v4.0.0"}`))
			}
		case "github.com":
			response.StatusCode = 302
			response.Header.Set("Location", githubReleases+"/tag/"+githubTag)
		default:
			t.Fatal(req.URL.Host)
		}
		return response, nil
	})}
	for _, tc := range []struct{ published, want string }{
		{"v4.0.10", "v4.0.10"}, {"v3.99.99", "v4.0.0"}, {"v4.0.0", "v4.0.0"}, {"v5.0.0-beta", "v4.0.0"},
	} {
		githubTag = tc.published
		if got, err := LatestReleaseTag(); err != nil || got != tc.want {
			t.Fatalf("GitHub %s: got %q, %v; want %q", tc.published, got, err, tc.want)
		}
	}
	githubTag = "v4.0.1"
	for _, tc := range []struct{ platform, asset string }{{"android", "AIClaw-android-arm64.apk"}, {"ios", "AIClaw-ios-arm64-unsigned.ipa"}} {
		want := "/v4.0.0/" + tc.asset
		got, err := ReleaseDownloadURL("v4.0.0", tc.platform, false)
		if err != nil || got != mirrorURL+want {
			t.Fatal(got, err)
		}
		got, err = ReleaseDownloadURL("v4.0.0", tc.platform, true)
		if err != nil || got != githubReleases+"/download"+want {
			t.Fatal(got, err)
		}
	}
	healthy = false
	if got, err := LatestReleaseTag(); got != "v4.0.1" || err != nil {
		t.Fatal(got, err)
	}
	if got, err := ReleaseDownloadURL("v4.0.1", "android", false); got != githubReleases+"/download/v4.0.1/AIClaw-android-arm64.apk" || err != nil {
		t.Fatal(got, err)
	}
	if _, err := ReleaseDownloadURL("../other", "ios", false); err == nil {
		t.Fatal("invalid tag accepted")
	}
}
