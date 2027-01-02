pub struct Function {
    pub name: String,
    pub complexity: usize,
}

#[derive(Default)]
pub struct Functions {
    scope: Vec<String>,
    open: Vec<usize>,
    all: Vec<Function>,
}

impl Functions {
    pub fn enter_scope(&mut self, name: String) {
        self.scope.push(name);
    }

    pub fn leave_scope(&mut self) {
        self.scope.pop();
    }

    pub fn enter(&mut self, name: String) {
        self.scope.push(name);
        self.open.push(self.all.len());
        self.all.push(Function {
            name: self.scope.join("::"),
            complexity: 1,
        });
    }

    pub fn leave(&mut self) {
        self.scope.pop();
        self.open.pop();
    }

    pub fn decide(&mut self, decisions: usize) {
        if let Some(&function) = self.open.last() {
            self.all[function].complexity += decisions;
        }
    }

    pub fn finish(self) -> Vec<Function> {
        self.all
    }
}
