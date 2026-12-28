; Runs ahead of a guest's profile, in the host's evaluator of the profile
; language. It replaces the procedures that take the names of things, so that
; each name in the guest's profile becomes what the host kernel knows it by.
;
; The names themselves are translated outside: `known` holds the translations,
; and an evaluation that comes across others ends with a list of them. A name's
; entry is the filter for it, or `#f` where the host's own is right, and for a
; resource that Rosemary keeps in a file its companion: the filter that finds
; that file.
;
; Comments take whole lines; the rest is put on one line, so that the host still
; counts the guest's own lines from one.
(letrec (
    (host-version version)
    (host-error error)
    (host-finalize #f)
    (host-allow #f)
    (host-deny #f)
    (host-literal #f)
    (host-subpath #f)
    (host-prefix #f)
    (host-regex #f)
    (host-global-name #f)
    (host-ipc-posix-name #f)
    (host-ipc-posix-name-prefix #f)
    (host-sysctl-name #f)
    (host-sysctl-name-prefix #f)
    (host-require-any #f)
    (host-require-all #f)
    (host-require-not #f)
    (wrappers '())
    (unknown '())
    (companions '())
    (partial '())
    (rules '())
    (known @KNOWN@)
    (companion (lambda (filter)
      (let ((found (assq filter companions))) (if found (cdr found) filter))))
    (partial? (lambda (filters)
      (cond ((null? filters) #f) ((memq (car filters) partial) #t) (else (partial? (cdr filters))))))
    (all? (lambda (is? items)
      (cond ((null? items) #t) ((is? (car items)) (all? is? (cdr items))) (else #f))))
    (translation (lambda (kind name)
      (let ((entry (assoc name (cdr (assoc kind known)))))
        (if entry (cdr entry)
          (begin
            (set! unknown (cons (list kind name) unknown))
            #f)))))
    (stop-if-unknown (lambda ()
      (if (not (null? unknown)) (host-error "@UNKNOWN@" unknown))))
; A combination of filters, whose companion is the same one of theirs.
    (combining (lambda (negates?) (lambda (host)
      (lambda filters
        (let ((made (apply host filters)))
          (if (partial? filters)
            (if negates?
              (host-error "Rosemary cannot negate a pattern of ipc-posix-name")
              (set! partial (cons made partial))))
          (if (not (all? (lambda (filter) (eq? filter (companion filter))) filters))
            (set! companions
              (cons (cons made (apply host (map companion filters))) companions)))
          made)))))
    (naming (lambda (kind) (lambda (host)
      (lambda names
        (if (or (null? names) (not (all? string? names)))
          (apply host names)
          (let ((made (map
                  (lambda (name)
                    (let ((entry (translation kind name)))
                      (if entry
                        (let ((filter (if (car entry) ((car entry)) (host name))))
                          (if (cadr entry)
                            (set! companions (cons (cons filter ((cadr entry))) companions)))
                          (if (caddr entry) (set! partial (cons filter partial)))
                          filter)
                        (host name))))
                  names)))
            (if (null? (cdr made)) (car made) (apply require-any made))))))))
    (opening (lambda (host)
      (lambda (name . rest)
        (let ((entry (translation "file" name)))
          (stop-if-unknown)
          (apply host (cons ((car entry)) rest))))))
    (refusing (lambda (name) (lambda (host)
      (lambda ignored
        (host-error (string-append "Rosemary cannot translate " (symbol->string name)))))))
    (acting (lambda (allows?) (lambda (host)
      (lambda arguments
        (let ((filters (filter sbpl-filter? arguments))
              (operations (map sbpl-operation-name (filter sbpl-operation? arguments))))
          (if (and (not allows?) (partial? filters))
            (host-error "Rosemary cannot deny a pattern of ipc-posix-name"))
          (set! rules (cons (list allows? operations filters) rules))
          (apply host arguments))))))
    (act (lambda (allows? operations filter)
      (apply (if allows? host-allow host-deny) (append operations (list filter)))))
; Say again, of the files in `whole` that stand for a resource, what the guest
; said of the operation that is `chain`'s first; the rest are the ones it is
; part of. The kernel asks the narrowest operation first and within one the last
; rule that has a filter, then the last that has none.
    (follow (lambda (chain operations whole)
      (for-each
        (lambda (name)
          (let* ((ours (filter (lambda (rule) (member name (cadr rule))) (reverse rules)))
                 (split (partition (lambda (rule) (null? (caddr rule))) ours)))
            (if (not (null? (car split)))
              (act (car (list-ref (car split) (- (length (car split)) 1))) operations whole))
            (for-each
              (lambda (rule)
                (act (car rule) operations
                  (host-require-all whole
                    (apply host-require-any (map companion (caddr rule))))))
              (cadr split))))
        (reverse chain))))
    (finalizing (lambda (host)
      (set! host-finalize host)
      (lambda ()
        (stop-if-unknown)
        @RUNTIME@
        (host-finalize))))
    (replace (lambda (name make)
      (if (defined? name)
        (let ((now (eval name)))
          (if (not (memq now wrappers))
            (let ((wrapper (make now)))
              (set! wrappers (cons wrapper wrappers))
              (eval (list 'set! name wrapper))))))))
    (install (lambda ()
      (if (not host-literal)
        (begin
          (set! host-allow allow)
          (set! host-deny deny)
          (set! host-literal literal)
          (set! host-subpath subpath)
          (set! host-prefix prefix)
          (set! host-regex regex)
          (set! host-global-name global-name)
          (set! host-ipc-posix-name ipc-posix-name)
          (set! host-ipc-posix-name-prefix ipc-posix-name-prefix)
          (set! host-sysctl-name sysctl-name)
          (set! host-sysctl-name-prefix sysctl-name-prefix)
          (set! host-require-any require-any)
          (set! host-require-all require-all)
          (set! host-require-not require-not)))
      (replace 'require-any (combining #f))
      (replace 'require-all (combining #f))
      (replace 'require-not (combining #t))
      (for-each
        (lambda (entry)
          (for-each (lambda (name) (replace name (naming (car entry)))) (cdr entry)))
        '(@NAMING@))
      (for-each (lambda (name) (replace name (refusing name))) '(@REFUSED@))
      (replace 'load opening)
      (replace 'open-input-file opening)
      (replace 'allow (acting #t))
      (replace 'deny (acting #f))
      (replace '%finalize finalizing)))
  )
  (set! version (lambda arguments
    (let ((result (apply host-version arguments)))
      (install)
      result))))
