package compile

import (
	"errors"
	"strings"
)

func normalizeKeys(input Object, path string) (Object, error) {
	output := Object{}
	for original, value := range input {
		key := strings.ReplaceAll(original, "_", "-")
		if _, ok := output[key]; ok {
			return nil, errors.New("conflicting canonical transport field")
		}
		if path == "proxy" && key == "headers" {
			output[key] = value
			continue
		}
		if child, ok := asObject(value); ok {
			normalized, err := normalizeKeys(child, path+"."+key)
			if err != nil {
				return nil, err
			}
			value = normalized
		} else if list, ok := value.([]any); ok {
			normalized := make([]any, len(list))
			for i, v := range list {
				if child, ok := asObject(v); ok {
					var err error
					normalized[i], err = normalizeKeys(child, path+"."+key)
					if err != nil {
						return nil, err
					}
				} else {
					normalized[i] = v
				}
			}
			value = normalized
		}
		output[key] = value
	}
	return output, nil
}

func normalizeNode(input Object) (Object, error) {
	return normalizeKeys(input, "proxy")
}
