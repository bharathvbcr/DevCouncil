package pkg

type Handle struct{}

func Open() (*Handle, error) {
	return &Handle{}, nil
}

func (h *Handle) Close() error {
	return nil
}
