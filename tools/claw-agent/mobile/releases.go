package mobile

import (
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"path"
	"regexp"
	"time"
)

const mirrorURL = "https://aiclaw.homes/downloads"
const githubReleases = "https://github.com/chowyu12/aiclaw/releases"

var stableTag = regexp.MustCompile(`^v[0-9]+\.[0-9]+\.[0-9]+$`)
var releaseClient = &http.Client{Timeout: 6 * time.Second, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}

func LatestReleaseTag() (string, error) {
	resp, err := releaseClient.Get(mirrorURL + "/latest.json")
	if err == nil {
		var release struct {
			Tag string `json:"tag_name"`
		}
		if resp.StatusCode == http.StatusOK {
			err = json.NewDecoder(io.LimitReader(resp.Body, 65536)).Decode(&release)
		}
		resp.Body.Close()
		if err == nil && stableTag.MatchString(release.Tag) {
			return release.Tag, nil
		}
	}
	resp, err = releaseClient.Head(githubReleases + "/latest")
	if err != nil {
		return "", err
	}
	defer resp.Body.Close()
	location, err := resp.Location()
	if err == nil && resp.StatusCode >= 300 && resp.StatusCode < 400 && location.Scheme == "https" && location.Host == "github.com" {
		tag := path.Base(location.Path)
		if stableTag.MatchString(tag) && location.String() == githubReleases+"/tag/"+tag {
			return tag, nil
		}
	}
	return "", errors.New("无法从官网或 GitHub 获取稳定版本")
}

func ReleaseDownloadURL(tag, platform string, backup bool) (string, error) {
	if !stableTag.MatchString(tag) {
		return "", errors.New("无效发布版本")
	}
	var asset string
	switch platform {
	case "android":
		asset = "AIClaw-android-arm64.apk"
	case "ios":
		asset = "AIClaw-ios-arm64-unsigned.ipa"
	default:
		return "", errors.New("未知移动平台")
	}
	suffix := tag + "/" + asset
	if !backup {
		url := mirrorURL + "/" + suffix
		resp, err := releaseClient.Head(url)
		if err == nil {
			resp.Body.Close()
			if resp.StatusCode == http.StatusOK && resp.ContentLength > 0 {
				return url, nil
			}
		}
	}
	return githubReleases + "/download/" + suffix, nil
}
