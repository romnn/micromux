{{- /* The Markdown copy of a screenshot is its dark image, which is also the README's fallback, and its caption. */ -}}
![{{ .Get "alt" }}]({{ printf "images/%s.png" (.Get "name") | absURL }})
{{- with .Get "caption" }}

{{ . }}
{{- end }}
