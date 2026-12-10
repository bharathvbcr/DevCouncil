package main

func helper(x int) int {
	return x + 1
}

func deadHelper() int {
	return 0
}

func main() {
	_ = helper(41)
}
