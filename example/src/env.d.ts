// Shapes of the bindings the runtime puts on `env`.
declare module '*.sql' {
  const text: string
  export default text
}

type QueryMethod = 'all' | 'get' | 'run' | 'values'

interface Database {
  query(sql: string, params?: unknown[], method?: QueryMethod): Promise<{ rows: any }>
  batch(statements: { sql: string; params?: unknown[]; method?: QueryMethod }[]): Promise<{ rows: any }[]>
}

interface Passwords {
  hash(password: string): Promise<string>
  verify(password: string, phc: string): Promise<boolean>
}

interface ServiceBinding {
  fetch(input: Request | string, init?: RequestInit): Promise<Response>
}
