package pkg

func (h *Handle) NewBuffer(n int) ([]byte, error) {
	return make([]byte, n), nil
}
