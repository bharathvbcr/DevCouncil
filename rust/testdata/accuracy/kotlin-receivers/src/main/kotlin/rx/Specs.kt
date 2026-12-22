package rx

class FileSpec {
    class Builder {
        fun note(text: String): Builder = this
    }

    companion object {
        fun builder(): Builder = Builder()
    }
}
